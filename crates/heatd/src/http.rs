use crate::config::Config;
use crate::infer::{Explanation, RoomModel};
use crate::explore::Explorer;
use crate::plan;
use crate::lake::{self, kind, Event, Label, Table, WatchRaw, WatchSensor};
use crate::rules::{presence_event, Tracker};
use crate::storage::{now_ms, AccessPoint, BatchBody, Motion, Power, ScanBody, Storage};
use crate::watchmatch::{Signal, WatchMatch};
use crate::config::{AuthMode, HttpSection};
use anyhow::{anyhow, bail, Context};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use matter_controller::MatterController;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use serde_json::{json, Value};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub storage: Arc<Storage>,
    pub sink: crate::lake::Sink,
    pub latest: crate::capture::Latest,
    pub status: crate::status::Status,
    pub model: Option<Arc<RoomModel>>,
    pub controller: Arc<dyn MatterController>,
    pub windows: Arc<Mutex<crate::window::Windows>>,
    pub commanded: Arc<Mutex<crate::rules::Commands>>,
    pub explorer: Arc<Mutex<Explorer>>,
    pub tracker: Arc<Mutex<Tracker>>,
    pub presfilter: Arc<Mutex<crate::presfilter::Shadow>>,
    pub batch_seq: Arc<AtomicU64>,
    pub watchmatch: WatchMatch,
    pub boost: crate::boost::Boost,
    pub room_model: crate::room_shadow::RoomModel,
    pub failsafe: crate::failsafe::Failsafe,
    pub devices: crate::devices::Devices,
    pub plans: crate::plan::Plans,
    pub assistant: crate::assistant::Assistant,
    pub evidence: crate::evidence::Evidence,
}

impl AppState {
    pub fn next_batch(&self) -> u64 {
        self.batch_seq.fetch_add(1, Ordering::SeqCst)
    }
}

pub struct ApiError(StatusCode, anyhow::Error);

impl ApiError {
    fn bad(msg: &str) -> Self {
        Self(StatusCode::BAD_REQUEST, anyhow::anyhow!(msg.to_string()))
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1.to_string()}))).into_response()
    }
}

type ApiResult = Result<Json<Value>, ApiError>;

#[derive(Deserialize)]
struct WindowBody {
    room: String,
    open: bool,
}

#[derive(Deserialize)]
struct WindowLabelBody {
    device: String,
    ts: i64,
    room: String,
    #[serde(default)]
    open: Option<bool>,
    #[serde(default)]
    answer: Option<WindowAnswer>,
    #[serde(default)]
    via: Option<String>,
    #[serde(default)]
    prompt_id: Option<String>,
    #[serde(default)]
    label_id: Option<String>,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum WindowAnswer {
    Yes,
    No,
    Unknown,
    Timeout,
    Voided,
}

impl WindowAnswer {
    fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
            Self::Timeout => "timeout",
            Self::Voided => "voided",
        }
    }
    fn resolve(answer: Option<Self>, open: Option<bool>) -> Result<Self, ApiError> {
        let from_open = open.map(|o| if o { Self::Yes } else { Self::No });
        match (answer, from_open) {
            (None, None) => Err(ApiError::bad("open or answer is required")),
            (None, Some(a)) | (Some(a), None) => Ok(a),
            (Some(a), Some(b)) if a == b || !matches!(a, Self::Yes | Self::No) => Ok(a),
            _ => Err(ApiError::bad("open contradicts answer")),
        }
    }
    fn open(self) -> Option<bool> {
        match self {
            Self::Yes => Some(true),
            Self::No => Some(false),
            _ => None,
        }
    }
}

const WINDOW_VIA: [&str; 7] = ["notification", "page", "self", "swipe", "expiry", "replaced", "undo"];

#[derive(Deserialize)]
struct LabelBody {
    device: String,
    from: i64,
    to: i64,
    #[serde(alias = "room")]
    label: String,
    #[serde(default)]
    heat: Option<bool>,
    #[serde(default)]
    label_id: Option<String>,
}

#[derive(Deserialize)]
struct VoidBody {
    device: String,
    label_id: String,
    #[serde(default)]
    ts: Option<i64>,
}

#[derive(Deserialize)]
struct MeasurementBody {
    device: String,
    ts: i64,
    #[serde(default)]
    device_ts: Option<i64>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    batch_id: Option<u64>,
    #[serde(alias = "aps")]
    measurements: Vec<Measurement>,
}

#[derive(Deserialize)]
struct Measurement {
    #[serde(alias = "bssid")]
    sender: String,
    rssi: i32,
    #[serde(default)]
    channel: Option<u8>,
    #[serde(default)]
    freq: Option<u16>,
}

const MAX_LABEL_SPAN_MS: i64 = 3_600_000;

pub fn channel_of(freq: u16) -> Option<u8> {
    match freq {
        2484 => Some(14),
        2412..=2472 => Some(((freq - 2407) / 5) as u8),
        5160..=5885 => Some(((freq - 5000) / 5) as u8),
        5955..=7115 => Some(((freq - 5950) / 5) as u8),
        _ => None,
    }
}

#[cfg(test)]
pub fn router(state: AppState) -> Router {
    let guard = Guard::unchecked(&state.config.http);
    router_with(state, guard)
}

pub fn router_with(state: AppState, guard: Guard) -> Router {
    let limit = guard.0.max_body;
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/api/scan", post(scan))
        .route("/api/scans", post(scans))
        .route("/api/state", get(api_state))
        .route("/api/snapshot", post(snapshot))
        .route("/api/window", post(window))
        .route("/api/boost", get(boost_state).post(boost))
        .route("/api/experiment", get(experiment_state).post(experiment))
        .route("/api/setpoint", get(setpoint_state).post(setpoint).delete(setpoint_clear))
        .route("/api/label", post(label))
        .route("/api/label/void", post(label_void))
        .route("/api/labels/progress", get(labels_progress))
        .route("/watch/measurement", post(watch_measurement))
        .route("/watch/sensors", post(watch_sensors))
        .route("/watch/label", post(label))
        .route("/watch/window_label", post(window_label))
        .route("/api/window_label", post(window_label))
        .route("/watch/label/void", post(label_void))
        .route("/api/ambient", post(ambient))
        .route("/api/usage", get(usage))
        .merge(crate::plan_http::routes())
        .route("/watch/update", get(update_manifest))
        .route("/watch/update.apk", get(update_apk))
        .layer(DefaultBodyLimit::max(limit))
        .layer(from_fn_with_state(guard, gate))
        .with_state(state)
}

pub const DEFAULT_TRUSTED: [&str; 8] = ["127.0.0.0/8", "::1/128", "10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16", "fc00::/7", "fe80::/10"];
const MIN_TOKEN_LEN: usize = 32;
const PLACEHOLDERS: [&str; 7] = ["change", "placeholder", "example", "replace", "your-token", "your_token", "xxxx"];
const LOG_EVERY: Duration = Duration::from_secs(600);
const WATCH_PATHS: [&str; 20] = [
    "/api/boost", "/api/experiment", "/api/label", "/api/label/void", "/api/labels/progress", "/api/scan", "/api/scans", "/api/setpoint", "/api/state",
    "/watch/label", "/watch/label/void", "/watch/measurement", "/watch/sensors", "/watch/update", "/watch/update.apk", "/watch/window_label",
    "/api/assistant", "/api/assistant/confirm", "/api/plans", "/api/plans/preview",
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let (host, prefix) = text.trim().split_once('/').map_or((text.trim(), None), |(h, p)| (h, Some(p)));
        let addr: IpAddr = host.parse().map_err(|_| anyhow!("bad address {host:?}"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.parse::<u8>().map_err(|_| anyhow!("bad prefix {p:?}"))?,
            None => max,
        };
        if prefix > max {
            bail!("prefix {prefix} exceeds {max}");
        }
        Ok(Self { addr, prefix })
    }

    fn bits(ip: IpAddr) -> (u128, u32) {
        match ip {
            IpAddr::V4(v) => (u32::from(v) as u128, 32),
            IpAddr::V6(v) => (u128::from(v), 128),
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ((a, width), (b, other)) = (Self::bits(self.addr), Self::bits(ip.to_canonical()));
        let shift = width - self.prefix as u32;
        width == other && a.checked_shr(shift).unwrap_or(0) == b.checked_shr(shift).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Open,
    Watch,
    Admin,
}

impl Scope {
    pub fn of(path: &str, metrics_admin: bool) -> Self {
        match path {
            "/health" => Self::Open,
            "/metrics" if !metrics_admin => Self::Open,
            p if WATCH_PATHS.contains(&p) || p.starts_with("/api/plans/") => Self::Watch,
            _ => Self::Admin,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Watch => "watch",
            Self::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presented {
    Missing,
    Invalid,
    Watch,
    Admin,
}

type Digest32 = [u8; 32];

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn read_token(role: &str, path: &str) -> anyhow::Result<Digest32> {
    let token = std::fs::read_to_string(path).with_context(|| format!("http.auth: {role} token file {path}"))?;
    let token = token.trim();
    let lower = token.to_ascii_lowercase();
    if token.len() < MIN_TOKEN_LEN || !token.chars().all(|c| c.is_ascii_graphic()) {
        bail!("http.auth: {role} token must be at least {MIN_TOKEN_LEN} printable characters without whitespace");
    }
    if PLACEHOLDERS.iter().any(|p| lower.contains(p)) || token.chars().collect::<HashSet<_>>().len() < 8 {
        bail!("http.auth: {role} token looks like a placeholder, generate a random one");
    }
    Ok(Sha256::digest(token.as_bytes()).into())
}

pub struct GuardState {
    nets: Option<Vec<Net>>,
    admin: Option<Digest32>,
    watch: Option<Digest32>,
    admin_mode: AuthMode,
    watch_mode: AuthMode,
    metrics_admin: bool,
    max_body: usize,
    timeout: Duration,
    counts: Mutex<BTreeMap<(&'static str, &'static str, &'static str), u64>>,
    rejected: AtomicU64,
    seen: Mutex<HashMap<(String, &'static str), Instant>>,
}

const ALWAYS_TRUSTED: [&str; 2] = ["127.0.0.0/8", "::1/128"];
const SEEN_MAX: usize = 1024;

#[derive(Clone)]
pub struct Guard(Arc<GuardState>);

impl Guard {
    fn build(http: &HttpSection, nets: Option<Vec<Net>>, admin: Option<Digest32>, watch: Option<Digest32>) -> Self {
        Self(Arc::new(GuardState {
            nets,
            admin,
            watch,
            admin_mode: if admin.is_some() { http.auth.admin_mode } else { AuthMode::Off },
            watch_mode: if watch.is_some() { http.auth.watch_mode } else { AuthMode::Off },
            metrics_admin: http.auth.metrics_require_admin,
            max_body: http.max_body_bytes,
            timeout: Duration::from_secs(http.request_timeout_s),
            counts: Mutex::new(BTreeMap::new()),
            rejected: AtomicU64::new(0),
            seen: Mutex::new(HashMap::new()),
        }))
    }

    #[cfg(test)]
    pub fn unchecked(http: &HttpSection) -> Self {
        Self::build(http, None, None, None)
    }

    pub fn load(http: &HttpSection) -> anyhow::Result<Self> {
        let nets = http.trusted_subnets.iter().map(String::as_str).chain(ALWAYS_TRUSTED).map(Net::parse).collect::<anyhow::Result<Vec<_>>>()?;
        if http.auth.admin_mode == AuthMode::Off && http.auth.watch_mode != AuthMode::Off {
            bail!("http.auth: watch_mode is set but admin_mode is off; enable the admin role too");
        }
        let load = |role: &str, mode: AuthMode, file: &str| (mode != AuthMode::Off).then(|| read_token(role, file)).transpose();
        let admin = load("admin", http.auth.admin_mode, &http.auth.admin_token_file)?;
        let watch = load("watch", http.auth.watch_mode, &http.auth.watch_token_file)?;
        if admin.is_some() && admin == watch {
            bail!("http.auth: admin and watch tokens must differ");
        }
        for (role, mode) in [("admin", http.auth.admin_mode), ("watch", http.auth.watch_mode)] {
            match mode {
                AuthMode::Off => eprintln!("http auth: warning, {role} role is not protected (set [http.auth] {role}_mode), requests are accepted without a token"),
                AuthMode::Log => eprintln!("http auth: {role} role in log mode, requests without a valid token are accepted and counted"),
                AuthMode::Enforce => {}
            }
        }
        Ok(Self::build(http, Some(nets), admin, watch))
    }

    pub fn presented(&self, header: Option<&str>) -> Presented {
        let Some(token) = header.and_then(|h| h.split_once(' ')).filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer")).map(|(_, t)| t.trim()) else {
            return Presented::Missing;
        };
        let digest = Sha256::digest(token.as_bytes());
        let is_admin = self.0.admin.as_ref().is_some_and(|d| ct_eq(d, &digest));
        let is_watch = self.0.watch.as_ref().is_some_and(|d| ct_eq(d, &digest));
        match (is_admin, is_watch) {
            (true, _) => Presented::Admin,
            (_, true) => Presented::Watch,
            _ => Presented::Invalid,
        }
    }

    pub fn trusted(&self, peer: Option<IpAddr>) -> bool {
        match (&self.0.nets, peer) {
            (None, _) => true,
            (Some(nets), Some(ip)) => nets.iter().any(|n| n.contains(ip)),
            (Some(_), None) => false,
        }
    }

    pub fn judge(&self, scope: Scope, presented: Presented) -> Option<(AuthMode, &'static str)> {
        let (mode, ok) = match scope {
            Scope::Open => return None,
            Scope::Watch => (self.0.watch_mode, matches!(presented, Presented::Admin | Presented::Watch)),
            Scope::Admin => (self.0.admin_mode, presented == Presented::Admin),
        };
        let result = match presented {
            Presented::Missing => "missing",
            Presented::Invalid => "invalid",
            _ => "forbidden",
        };
        (mode != AuthMode::Off && !ok).then_some((mode, result))
    }

    fn note(&self, key: String, scope: &'static str, line: impl FnOnce() -> String) {
        let mut seen = self.0.seen.lock().unwrap();
        let due = seen.get(&(key.clone(), scope)).is_none_or(|t| t.elapsed() >= LOG_EVERY);
        if due {
            if seen.len() >= SEEN_MAX {
                seen.retain(|_, t| t.elapsed() < LOG_EVERY);
            }
            seen.insert((key, scope), Instant::now());
            eprintln!("{}", line());
        }
    }

    pub fn metrics(&self) -> String {
        let mut out = String::from("# HELP heatd_http_auth_failures_total requests without sufficient token per scope, mode and result
# TYPE heatd_http_auth_failures_total counter
");
        for ((scope, mode, result), n) in self.0.counts.lock().unwrap().iter() {
            out.push_str(&format!("heatd_http_auth_failures_total{{scope=\"{scope}\",mode=\"{mode}\",result=\"{result}\"}} {n}
"));
        }
        out.push_str(&format!("# HELP heatd_http_source_rejected_total requests from outside the trusted subnets
# TYPE heatd_http_source_rejected_total counter
heatd_http_source_rejected_total {}
# HELP heatd_http_auth_enforcing 1 if the role rejects requests without a valid token
# TYPE heatd_http_auth_enforcing gauge
", self.0.rejected.load(Ordering::Relaxed)));
        for (role, mode) in [("admin", self.0.admin_mode), ("watch", self.0.watch_mode)] {
            out.push_str(&format!("heatd_http_auth_enforcing{{role=\"{role}\"}} {}
", u8::from(mode == AuthMode::Enforce)));
        }
        out
    }
}

fn refuse(status: StatusCode, message: &str) -> Response {
    let mut response = (status, Json(json!({"error": message}))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(axum::http::header::WWW_AUTHENTICATE, axum::http::HeaderValue::from_static("Bearer"));
    }
    response
}

async fn gate(State(guard): State<Guard>, mut req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let who = peer.map_or_else(|| "unknown".to_string(), |ip| ip.to_string());
    if !guard.trusted(peer) {
        guard.0.rejected.fetch_add(1, Ordering::Relaxed);
        guard.note(who.clone(), "source", || format!("http: request from {who} outside the trusted subnets rejected"));
        return refuse(StatusCode::FORBIDDEN, "Verboten: Quelladresse nicht im vertrauten Netz");
    }
    let scope = Scope::of(req.uri().path(), guard.0.metrics_admin);
    let header = req.headers().get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok());
    if let Some((mode, result)) = guard.judge(scope, guard.presented(header)) {
        let label = if mode == AuthMode::Enforce { "enforce" } else { "log" };
        *guard.0.counts.lock().unwrap().entry((scope.name(), label, result)).or_insert(0) += 1;
        guard.note(who.clone(), scope.name(), || format!("http auth: {} {} from {who} without sufficient token ({result}, {label})", req.method(), req.uri().path()));
        if mode == AuthMode::Enforce {
            return match result {
                "forbidden" => refuse(StatusCode::FORBIDDEN, "Verboten: Token hat keine Berechtigung fuer diesen Endpunkt"),
                _ => refuse(StatusCode::UNAUTHORIZED, "Nicht autorisiert: Bearer-Token fehlt oder ungueltig"),
            };
        }
    }
    let declared = req.headers().get(axum::http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > guard.0.max_body) {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "Anfrage zu gross");
    }
    req.extensions_mut().insert(guard.clone());
    let timeout = guard.0.timeout;
    tokio::time::timeout(timeout, next.run(req)).await.unwrap_or_else(|_| refuse(StatusCode::GATEWAY_TIMEOUT, "Zeitueberschreitung der Anfrage"))
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    let mut body = state.status.health(crate::lake::now_us());
    let windows = state.windows.lock().unwrap();
    body["windows"] = state.config.rooms.iter().map(|r| json!({"room": r.name, "window": windows.view(&r.name, now_ms())})).collect();
    Json(body)
}

async fn metrics(State(state): State<AppState>, Extension(guard): Extension<Guard>) -> impl IntoResponse {
    let now = now_ms();
    let mut ages = String::from("# HELP heatd_reading_age_seconds age of the last value per node and attribute
# TYPE heatd_reading_age_seconds gauge
");
    state.latest.all().iter().for_each(|r| ages.push_str(&format!("heatd_reading_age_seconds{{node=\"{}\",attribute=\"{}\"}} {}
", r.node, r.attribute, ((now - r.ts) as f64 / 1000.0).max(0.0))));
    let phone = state.config.presence.phone.as_ref().map_or(String::new(), |_| format!("# HELP heatd_phone_present 1 if the phone vouches for presence (seen in the LAN within the grace)
# TYPE heatd_phone_present gauge
heatd_phone_present {}
", u8::from(state.tracker.lock().unwrap().phone().vouch)));
    let comfort = format!("# HELP heatd_comfort_weather_offset_k weather dependent comfort offset added to awake setpoints
# TYPE heatd_comfort_weather_offset_k gauge
heatd_comfort_weather_offset_k {}
", state.config.comfort.weather.offset(crate::rules::comfort_outdoor(&state)));
    ([(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], format!("{}{}{}{}{ages}{phone}{comfort}{}{}", state.status.metrics(crate::lake::now_us()), state.windows.lock().unwrap().metrics(), state.boost.metrics(), state.commanded.lock().unwrap().budget.metrics(&state.config.rooms, now, state.config.raise_budget_per_hour), crate::plan::metrics(&state, chrono::Local::now().naive_local()), guard.metrics()))
}

const MAX_FUTURE_MS: i64 = 300_000;

struct Outcome {
    stored: usize,
    duplicate: bool,
    room: Option<(String, i64)>,
    explanation: Explanation,
    matched: Option<Value>,
}

fn attribution(out: Option<&Outcome>) -> Value {
    match out.and_then(|o| o.room.as_ref().map(|r| (o, &r.0))) {
        Some((o, label)) => json!({"probability": o.explanation.probability(label), "rooms": o.explanation.rooms, "aps": o.explanation.aps}),
        None => json!({"probability": null, "rooms": [], "aps": []}),
    }
}

fn merge(response: &mut Value, extra: Value) {
    for (k, v) in extra.as_object().unwrap() {
        response[k] = v.clone();
    }
}

fn ingest(state: &AppState, body: &ScanBody, received: i64, raw: bool) -> Result<Outcome, ApiError> {
    if state.watchmatch.is_anchor(&body.device) {
        if body.id.as_ref().is_some_and(|id| !state.storage.claim_id(&body.device, id).unwrap_or(true)) {
            return Ok(Outcome { stored: 0, duplicate: true, room: None, explanation: Explanation::default(), matched: None });
        }
        if raw {
            let batch = state.next_batch();
            let aps = body.aps.iter().map(|a| (a.bssid.clone(), a.rssi, None, u16::try_from(a.freq).ok()));
            if let Err(e) = raw_rows(state, &body.device, body.ts.min(received), None, received, batch, aps) {
                eprintln!("watch_raw: {e}");
            }
        }
        return Ok(Outcome { stored: body.aps.len(), duplicate: false, room: None, explanation: Explanation::default(), matched: None });
    }
    let mut body = body.clone();
    if body.ts > received + MAX_FUTURE_MS {
        eprintln!("scan ts from {} is {} ms in the future, clamped to received_at", body.device, body.ts - received);
        body.ts = received;
    }
    let mut room = None;
    let mut explanation = Explanation::default();
    if let Some(model) = state.model.as_ref().filter(|_| !body.aps.is_empty()) {
        room = Some(model.predict(&body.aps)?);
        explanation = model.explain(&body.aps).unwrap_or_else(|e| {
            eprintln!("explain failed for {}: {e}", body.device);
            Explanation::default()
        });
    }
    let prediction = room.as_ref().map(|(label, probability)| (label.as_str(), *probability));
    let done = state.storage.ingest(&body, received, prediction)?;
    let matched = if done.duplicate { None } else { record_scan(state, &body, received, room.as_ref(), &explanation, raw) };
    Ok(Outcome { stored: done.stored, duplicate: done.duplicate, room: room.map(|r| (r.0, body.ts)), explanation, matched })
}

fn raw_rows(state: &AppState, device: &str, ts_ms: i64, device_ts: Option<i64>, received_ms: i64, batch_id: u64, aps: impl Iterator<Item = (String, i32, Option<u8>, Option<u16>)>) -> anyhow::Result<usize> {
    let rows: Vec<WatchRaw> = aps
        .map(|(sender, rssi, channel, freq)| WatchRaw {
            ts: ts_ms * 1000,
            device_ts: device_ts.map(|t| t * 1000),
            sender: sender.to_lowercase(),
            rssi: rssi.clamp(i8::MIN as i32, i8::MAX as i32) as i8,
            channel: channel.or_else(|| freq.and_then(channel_of)),
            batch_id,
            device: device.into(),
            freq,
            received_ts: Some(received_ms * 1000),
            sensor_type: Some("rssi".into()),
            value: Some(rssi as f32),
            ..Default::default()
        })
        .collect();
    let n = rows.len();
    state.sink.append_many(rows)?;
    Ok(n)
}

fn record_scan(state: &AppState, body: &ScanBody, received: i64, room: Option<&(String, f64)>, explanation: &Explanation, raw: bool) -> Option<Value> {
    if raw {
        let batch = state.next_batch();
        if let Err(e) = raw_rows(state, &body.device, body.ts, None, received, batch, body.aps.iter().map(|a| (a.bssid.clone(), a.rssi, None, u16::try_from(a.freq).ok()))) {
            eprintln!("watch_raw: {e}");
        }
    }
    let heat = body.heat.unwrap_or(true);
    if let Some(label) = body.label.as_deref().filter(|l| !l.is_empty()) {
        let row = Label { ts: body.ts * 1000, room: label.into(), source: "watch".into(), device: Some(body.device.clone()), heat: Some(heat), label_id: body.label_id.clone(), ..Default::default() };
        if let Err(e) = state.sink.append(row) {
            eprintln!("labels: {e}");
        }
    }
    if heat && (!body.aps.is_empty() || body.label.as_deref().is_some_and(|l| !l.is_empty())) {
        state.watchmatch.note_stay(&body.device, body.ts, body.label.as_deref(), body.label_id.as_deref());
    }
    let detail = json!({"device": body.device, "received_ts": received * 1000, "motion": body.motion, "power": body.power, "queued": body.queued, "n_aps": body.aps.len(), "heat": heat, "away": body.away, "bedtime": body.bedtime, "id": body.id, "app": body.app_version, "net": body.info.as_ref().and_then(|i| i.diag.clone())});
    let mut state_event = Event::now(kind::WATCH_STATE, "watch").with_detail(detail);
    state_event.ts = body.ts * 1000;
    if let Err(e) = state.sink.append(state_event) {
        eprintln!("watch_state: {e}");
    }
    if let Some((label, probability)) = room {
        let probs: serde_json::Map<String, Value> = explanation.rooms.iter().map(|r| (r.room.clone(), json!(r.p))).collect();
        let model_id = std::path::Path::new(&state.config.model_path).file_name().map(|f| f.to_string_lossy().into_owned());
        let row = Label {
            ts: body.ts * 1000,
            room: label.clone(),
            source: "model".into(),
            device: Some(body.device.clone()),
            confidence: Some(*probability as f32),
            model_id,
            probs: (!probs.is_empty()).then(|| Value::Object(probs).to_string()),
            ..Default::default()
        };
        if let Err(e) = state.sink.append(row) {
            eprintln!("labels: {e}");
        }
    }
    if let Some(power) = body.power {
        state.watchmatch.signals(&body.device, [(body.ts, Signal::OnBody(power != Power::Offbody))]);
    }
    let pairs: Vec<(String, i32)> = body.aps.iter().map(|a| (a.bssid.clone(), a.rssi)).collect();
    let matched = state.watchmatch.scan_match(&body.device, body.ts, received, &pairs);
    if !state.watchmatch.is_anchor(&body.device) {
        state.presfilter.lock().unwrap().watch(body.ts, received, body.away, body.bedtime, body.motion, body.power);
    }
    let transitions = {
        let mut tracker = state.tracker.lock().unwrap();
        let mut out: Vec<(String, crate::rules::Transition)> = if body.away { Vec::new() } else { tracker.poll(body.ts, state.config.away_guard_minutes, None) };
        out.extend(tracker.observe(&body.device, body.ts, body.away, body.motion, body.power).map(|t| (body.device.clone(), t)));
        if let Some(info) = body.info.as_ref().filter(|i| i.hb) {
            tracker.note_heartbeat(&body.device, body.ts, received, info.leaving);
        }
        out
    };
    for (device, t) in transitions {
        let mut event = presence_event(&device, t);
        if t == crate::rules::Transition::Arrived {
            event.ts = body.ts * 1000;
        }
        if let Err(e) = state.sink.append(event) {
            eprintln!("presence event: {e}");
        }
    }
    matched
}

const SENSOR_TYPES: [&str; 7] = ["rssi", "temp", "hr", "offbody", "motion", "battery", "charging"];

#[derive(Deserialize)]
struct LongBody {
    device: String,
    batch_id: Value,
    #[serde(default)]
    clock_offset_ms: Option<i64>,
    samples: Vec<Sample>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    motion: Option<Motion>,
    #[serde(default)]
    power: Option<Power>,
    #[serde(default)]
    away: Option<bool>,
    #[serde(default)]
    bedtime: Option<bool>,
    #[serde(default)]
    heat: Option<bool>,
    #[serde(default)]
    label_id: Option<String>,
    #[serde(default)]
    queued: Option<bool>,
    #[serde(default)]
    app_version: Option<String>,
}

impl LongBody {
    fn scan_body(&self, received: i64) -> Option<ScanBody> {
        let carries = self.id.is_some() || self.label.is_some() || self.motion.is_some() || self.power.is_some() || self.away.is_some() || self.bedtime.is_some() || self.queued.is_some();
        let rssi: Vec<&Sample> = self.samples.iter().filter(|s| s.sensor_type == "rssi").collect();
        let ts = rssi.iter().map(|s| s.ts.min(received + MAX_FUTURE_MS)).max()?;
        carries.then(|| ScanBody {
            ts,
            device: self.device.clone(),
            id: self.id.clone(),
            label: self.label.clone(),
            aps: rssi.iter().map(|s| AccessPoint { bssid: s.sender.clone().unwrap_or_default().to_lowercase(), rssi: s.value.round() as i32, freq: s.freq.map_or(0, i32::from) }).collect(),
            motion: self.motion,
            queued: self.queued.unwrap_or(false),
            power: self.power,
            away: self.away.unwrap_or(false),
            bedtime: self.bedtime,
            heat: self.heat,
            label_id: self.label_id.clone(),
            info: None,
            app_version: self.app_version.clone(),
        })
    }
}

#[derive(Deserialize)]
struct Sample {
    #[serde(default)]
    elapsed_ns: Option<i64>,
    ts: i64,
    sensor_type: String,
    #[serde(default)]
    sensor_name: Option<String>,
    value: f64,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    channel: Option<u8>,
    #[serde(default)]
    freq: Option<u16>,
}

fn batch_number(id: &Value) -> Result<(u64, String), ApiError> {
    match id {
        Value::Number(n) => n.as_u64().map(|v| (v, v.to_string())).ok_or_else(|| ApiError::bad("batch_id must be a non-negative integer or a string")),
        Value::String(t) if !t.is_empty() => Ok((t.parse().unwrap_or_else(|_| crate::watchmatch::hash64(t)), t.clone())),
        _ => Err(ApiError::bad("batch_id must be a non-negative integer or a string")),
    }
}

fn long_rows(body: &LongBody, batch: u64, received: i64) -> Result<Vec<WatchRaw>, ApiError> {
    body.samples
        .iter()
        .map(|s| {
            if !SENSOR_TYPES.contains(&s.sensor_type.as_str()) {
                return Err(ApiError::bad(&format!("unknown sensor_type {} (expected {})", s.sensor_type, SENSOR_TYPES.join(", "))));
            }
            let rssi = s.sensor_type == "rssi";
            let sender = s.sender.as_deref().map(str::to_lowercase).filter(|x| !x.is_empty());
            if rssi && sender.is_none() {
                return Err(ApiError::bad("rssi samples need a sender"));
            }
            if !s.value.is_finite() {
                return Err(ApiError::bad("value must be finite"));
            }
            Ok(WatchRaw {
                ts: s.ts.min(received + MAX_FUTURE_MS) * 1000,
                sender: sender.unwrap_or_default(),
                rssi: if rssi { s.value.round().clamp(i8::MIN as f64, i8::MAX as f64) as i8 } else { 0 },
                channel: s.channel.or_else(|| s.freq.and_then(channel_of)),
                batch_id: batch,
                device: body.device.clone(),
                freq: s.freq,
                received_ts: Some(received * 1000),
                elapsed_ns: s.elapsed_ns,
                clock_offset_ms: body.clock_offset_ms.map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
                sensor_type: Some(s.sensor_type.clone()),
                sensor_name: s.sensor_name.clone(),
                value: Some(s.value as f32),
                unit: s.unit.clone(),
                ..Default::default()
            })
        })
        .collect()
}

fn feed_matcher(state: &AppState, body: &LongBody, received: i64, scans_fed: bool) -> Option<Value> {
    let ts = |s: &Sample| s.ts.min(received + MAX_FUTURE_MS);
    let charging: std::collections::BTreeMap<i64, bool> = body.samples.iter().filter(|s| s.sensor_type == "charging").map(|s| (ts(s), s.value >= 0.5)).collect();
    let mut signals = Vec::new();
    let mut scans: std::collections::BTreeMap<i64, Vec<(String, i32)>> = Default::default();
    let mut counts: std::collections::BTreeMap<&str, u64> = Default::default();
    for s in &body.samples {
        *counts.entry(s.sensor_type.as_str()).or_default() += 1;
        match s.sensor_type.as_str() {
            "rssi" => scans.entry(ts(s)).or_default().push((s.sender.clone().unwrap_or_default(), s.value.round() as i32)),
            "hr" => signals.push((ts(s), Signal::Hr(s.value))),
            "motion" => signals.push((ts(s), Signal::Motion(s.value))),
            "offbody" => signals.push((ts(s), Signal::OnBody(s.value >= 0.5))),
            "charging" => signals.push((ts(s), Signal::Charging(s.value >= 0.5))),
            "battery" => state.status.watch_battery(ts(s) * 1000, s.value, charging.range(..=ts(s)).next_back().is_some_and(|c| *c.1)),
            _ => {}
        }
    }
    counts.iter().for_each(|(t, n)| state.status.watch_samples(t, *n));
    state.watchmatch.signals(&body.device, signals);
    if scans_fed {
        return None;
    }
    scans.into_iter().filter_map(|(t, aps)| state.watchmatch.scan_match(&body.device, t, received, &aps)).collect::<Vec<_>>().pop()
}

async fn flushed(state: &AppState, table: Table) -> Result<(), ApiError> {
    let sink = state.sink.clone();
    tokio::task::spawn_blocking(move || sink.flush_table(table)).await.map_err(anyhow::Error::from)??;
    Ok(())
}

async fn watch_long(state: AppState, body: LongBody) -> ApiResult {
    let received = now_ms();
    let (batch, key) = batch_number(&body.batch_id)?;
    let key = format!("batch:{key}");
    if state.storage.seen_id(&body.device, &key)? {
        return Ok(Json(json!({"stored": 0, "duplicate": true, "batch_id": batch})));
    }
    let rows = long_rows(&body, batch, received)?;
    let stored = rows.len();
    if state.watchmatch.is_anchor(&body.device) {
        state.sink.append_many(rows)?;
        flushed(&state, Table::WatchRaw).await?;
        state.storage.claim_id(&body.device, &key)?;
        return Ok(Json(json!({"stored": stored, "batch_id": batch, "anchor": true})));
    }
    let scan = body.scan_body(received).map(|s| ingest(&state, &s, received, false)).transpose()?;
    state.sink.append_many(rows)?;
    flushed(&state, Table::WatchRaw).await?;
    state.storage.claim_id(&body.device, &key)?;
    let fed = feed_matcher(&state, &body, received, scan.is_some());
    let mut response = json!({"stored": stored, "batch_id": batch});
    if let Some(m) = scan.as_ref().and_then(|o| o.matched.clone()).or(fed) {
        response["match"] = m;
    }
    if let Some(out) = &scan {
        response["room"] = json!(out.room.as_ref().map(|r| r.0.clone()));
        merge(&mut response, attribution(Some(out)));
        if out.duplicate {
            response["duplicate"] = json!(true);
        }
    }
    Ok(Json(response))
}

async fn watch_measurement(State(state): State<AppState>, Json(value): Json<Value>) -> ApiResult {
    if value.get("samples").is_some() {
        let body: LongBody = serde_json::from_value(value).map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.into()))?;
        return watch_long(state, body).await;
    }
    let body: MeasurementBody = serde_json::from_value(value).map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.into()))?;
    let received = now_ms();
    if let Some(id) = &body.id {
        if state.storage.seen_id(&body.device, id)? {
            return Ok(Json(json!({"stored": 0, "duplicate": true})));
        }
    }
    let batch = body.batch_id.unwrap_or_else(|| state.next_batch());
    let ts = body.ts.min(received + MAX_FUTURE_MS);
    let pairs: Vec<(String, i32)> = body.measurements.iter().map(|m| (m.sender.clone(), m.rssi)).collect();
    let aps = body.measurements.into_iter().map(|m| (m.sender, m.rssi, m.channel, m.freq));
    let stored = raw_rows(&state, &body.device, ts, body.device_ts, received, batch, aps)?;
    flushed(&state, Table::WatchRaw).await?;
    if let Some(id) = &body.id {
        state.storage.claim_id(&body.device, id)?;
    }
    let mut response = json!({"stored": stored, "batch_id": batch});
    if state.watchmatch.is_anchor(&body.device) {
        response["anchor"] = json!(true);
        return Ok(Json(response));
    }
    state.status.watch_samples("rssi", stored as u64);
    if let Some(m) = state.watchmatch.scan_match(&body.device, ts, received, &pairs) {
        response["match"] = m;
    }
    Ok(Json(response))
}

#[derive(Deserialize)]
struct SensorsBody {
    #[serde(default)]
    ts: Option<i64>,
    #[serde(default)]
    app_version: Option<String>,
    sensors: Vec<SensorBody>,
}

#[derive(Deserialize)]
struct SensorBody {
    #[serde(alias = "name")]
    sensor_name: String,
    #[serde(alias = "type")]
    android_type: i32,
    #[serde(default)]
    vendor: Option<String>,
    #[serde(default)]
    resolution: Option<f32>,
    #[serde(default, alias = "maxRange")]
    max_range: Option<f32>,
    #[serde(default)]
    app_version: Option<String>,
}

async fn watch_sensors(State(state): State<AppState>, Json(body): Json<SensorsBody>) -> ApiResult {
    if body.sensors.is_empty() {
        return Err(ApiError::bad("sensors must not be empty"));
    }
    let ts = body.ts.unwrap_or_else(now_ms).min(now_ms() + MAX_FUTURE_MS) * 1000;
    let rows: Vec<WatchSensor> = body
        .sensors
        .into_iter()
        .map(|s| WatchSensor { ts, sensor_name: s.sensor_name, android_type: s.android_type, vendor: s.vendor, resolution: s.resolution, max_range: s.max_range, app_version: s.app_version.or_else(|| body.app_version.clone()) })
        .collect();
    let stored = rows.len();
    state.sink.append_many(rows)?;
    flushed(&state, Table::WatchSensors).await?;
    Ok(Json(json!({"stored": stored})))
}

async fn scan(State(state): State<AppState>, Json(body): Json<ScanBody>) -> ApiResult {
    let out = ingest(&state, &body, now_ms(), true)?;
    let mut response = json!({"stored": out.stored, "room": out.room.as_ref().map(|r| r.0.clone())});
    merge(&mut response, attribution(Some(&out)));
    if let Some(m) = out.matched {
        response["match"] = m;
    }
    if out.duplicate {
        response["duplicate"] = json!(true);
    }
    add_alerts(&state, &mut response);
    if let Some(prompt) = window_prompt(&state, [&body]) {
        response["window_prompt"] = prompt;
    }
    Ok(Json(response))
}

fn add_alerts(state: &AppState, response: &mut Value) {
    let alerts = crate::node_health::alerts(state);
    if let Some(first) = alerts.first() {
        response["alert"] = first.clone();
        response["alerts"] = Value::Array(alerts);
    }
}

fn window_prompt<'a>(state: &AppState, scans: impl IntoIterator<Item = &'a ScanBody>) -> Option<Value> {
    let home = scans.into_iter().any(|s| !s.away && !s.queued && !state.watchmatch.is_anchor(&s.device));
    home.then(|| state.windows.lock().unwrap().prompt(&state.config.window, now_ms())).flatten()
}

async fn scans(State(state): State<AppState>, Json(body): Json<BatchBody>) -> ApiResult {
    let received = now_ms();
    let (mut stored, mut duplicates) = (0, 0);
    let mut latest: Option<Outcome> = None;
    let mut matched: Option<(i64, Value)> = None;
    let mut ordered: Vec<&ScanBody> = body.scans.iter().collect();
    ordered.sort_by_key(|s| s.ts);
    for scan in ordered {
        let out = ingest(&state, scan, received, true)?;
        if let Some(m) = out.matched.clone().filter(|_| matched.as_ref().is_none_or(|l| scan.ts >= l.0)) {
            matched = Some((scan.ts, m));
        }
        stored += out.stored;
        duplicates += usize::from(out.duplicate);
        if out.room.as_ref().is_some_and(|r| latest.as_ref().and_then(|l| l.room.as_ref()).is_none_or(|l| r.1 >= l.1)) {
            latest = Some(out);
        }
    }
    let mut response = json!({"stored": stored, "accepted": body.scans.len(), "duplicates": duplicates, "room": latest.as_ref().and_then(|o| o.room.as_ref().map(|r| r.0.clone()))});
    merge(&mut response, attribution(latest.as_ref()));
    if let Some((_, m)) = matched {
        response["match"] = m;
    }
    add_alerts(&state, &mut response);
    if let Some(prompt) = window_prompt(&state, &body.scans) {
        response["window_prompt"] = prompt;
    }
    Ok(Json(response))
}

fn comfort_view(state: &AppState) -> Value {
    let outdoor = crate::rules::comfort_outdoor(state);
    json!({"enabled": state.config.comfort.weather.enabled, "outdoor_c": outdoor, "weather_offset_k": state.config.comfort.weather.offset(outdoor)})
}

async fn api_state(State(state): State<AppState>) -> ApiResult {
    let readings = state.latest.all();
    let (now, now_us) = (now_ms(), crate::lake::now_us());
    let setpoints = state.storage.last_setpoints()?;
    let (phone, presence) = phone_presence_view(&state, now);
    let windows = state.windows.lock().unwrap();
    let open = windows.open_rooms();
    let commands = state.commanded.lock().unwrap();
    let (plans, local) = (state.plans.list(), chrono::Local::now().naive_local());
    let rooms: Vec<Value> = state
        .config
        .rooms
        .iter()
        .map(|room| {
            let nodes: Vec<Value> = room
                .nodes
                .iter()
                .map(|&node| {
                    let reading = |name: &str| readings.iter().find(|r| r.node == node && r.attribute == name).map(|r| r.value);
                    let age = |name: &str| readings.iter().find(|r| r.node == node && r.attribute == name).map(|r| ((now - r.ts) as f64 / 1000.0).max(0.0));
                    let report_age = readings.iter().filter(|r| r.node == node).map(|r| r.ts * 1000).chain(state.status.last_report_us(node)).max().map(|t| ((now_us - t) as f64 / 1e6).max(0.0));
                    let setpoint = setpoints.iter().find(|s| s.node == node);
                    json!({
                        "node": node,
                        "local_temperature": reading("local_temperature"),
                        "local_temperature_age_s": age("local_temperature"),
                        "occupied_heating_setpoint": reading("occupied_heating_setpoint"),
                        "occupied_heating_setpoint_age_s": age("occupied_heating_setpoint"),
                        "system_mode": reading("system_mode"),
                        "system_mode_age_s": age("system_mode"),
                        "pi_heating_demand": reading("pi_heating_demand"),
                        "pi_heating_demand_age_s": age("pi_heating_demand"),
                        "last_report_age_s": report_age,
                        "stale": report_age.is_none_or(|a| a > state.config.stale.after_s as f64),
                        "commanded_setpoint": commands.target(node),
                        "health": state.status.node_health_view(node, now_us),
                        "manual_hold": commands.hold(node).map(|h| h.view()),
                        "reason": setpoint.map(|s| s.reason.clone()),
                        "setpoint_ts": setpoint.map(|s| s.ts),
                    })
                })
                .collect();
            json!({"name": room.name, "window_open": open.contains(&room.name), "window": windows.view(&room.name, now_ms()), "boost": state.boost.view(&room.name), "room_model": state.room_model.view(&room.name), "manual": room.nodes.iter().find_map(|n| commands.hold(*n)).map(|h| h.view()), "raise_budget": commands.budget.view(room, now, state.config.raise_budget_per_hour), "plans": plan::active_in(&plans, &room.name, local).iter().map(|p| p.view()).collect::<Vec<_>>(), "nodes": nodes})
        })
        .collect();
    Ok(Json(json!({"alerts": crate::node_health::alerts(&state), "phone": phone, "presence": presence, "rooms": rooms, "devices": devices_view(&state)?, "supply": windows.supply_view(&state.config, now_ms()), "failsafe": state.failsafe.view(), "matter_devices": state.devices.view(crate::lake::now_us()), "boost": state.boost.summary(), "comfort": comfort_view(&state), "experiment": commands.messfahrt.view(now_ms()), "br_watchdog": state.status.br_view(crate::lake::now_us()), "evidence": state.evidence.view()})))
}

fn phone_presence_view(state: &AppState, now: i64) -> (Value, Value) {
    let (vouch, phone) = {
        let tracker = state.tracker.lock().unwrap();
        (tracker.phone().vouch, tracker.phone().view(now))
    };
    let presence = crate::rules::current_presence(state, now).ok().flatten().map(|p| {
        let occupancy = match p.occupancy(&state.config) {
            crate::rules::Occupancy::Room(r) => r.to_string(),
            crate::rules::Occupancy::Away => "away".into(),
            crate::rules::Occupancy::Unknown => "unknown".into(),
        };
        json!({"occupancy": occupancy, "source": p.source, "why": vouch.then_some(crate::phone::WHY)})
    });
    (if state.config.presence.phone.is_some() { phone } else { Value::Null }, json!(presence))
}

fn devices_view(state: &AppState) -> anyhow::Result<Vec<Value>> {
    let rows = state.storage.last_predictions()?;
    let mut out: Vec<Value> = rows.iter().map(|p| json!(p)).collect();
    for (device, room, ts) in state.watchmatch.holds() {
        if rows.iter().all(|p| p.device != device || p.ts < ts) {
            out.retain(|v| v["device"] != json!(device));
            out.push(json!({"device": device, "room": room, "probability": null, "ts": ts}));
        }
    }
    Ok(out)
}

async fn snapshot(State(state): State<AppState>) -> ApiResult {
    state.storage.snapshot(&state.config.snapshot_path)?;
    Ok(Json(json!({"path": state.config.snapshot_path})))
}

async fn window(State(state): State<AppState>, Json(body): Json<WindowBody>) -> Response {
    let intent = if body.open { crate::intent::Intent::WindowOpen { room: body.room } } else { crate::intent::Intent::WindowClose { room: body.room } };
    let reply = crate::intent::apply(&state, intent);
    (reply.status, Json(reply.body)).into_response()
}

#[derive(Deserialize)]
struct BoostBody {
    room: String,
    minutes: Option<f64>,
}

async fn boost(State(state): State<AppState>, Json(body): Json<BoostBody>) -> Response {
    let reply = crate::intent::apply(&state, crate::intent::Intent::Boost { room: body.room, minutes: body.minutes });
    (reply.status, Json(reply.body)).into_response()
}

#[derive(Deserialize)]
struct SetpointBody {
    room: String,
    celsius: Option<f64>,
    hold_min: Option<f64>,
    #[serde(default)]
    clear: bool,
    source: Option<String>,
}

#[derive(Deserialize)]
struct ClearQuery {
    room: String,
    source: Option<String>,
}

async fn manual_reply(state: AppState, intent: crate::intent::Intent) -> Response {
    let reply = crate::intent::apply(&state, intent);
    let sink = state.sink.clone();
    if let Ok(Err(e)) = tokio::task::spawn_blocking(move || sink.flush().map(|_| ())).await {
        eprintln!("setpoint flush: {e:#}");
    }
    state.boost.waker().notify_one();
    (reply.status, Json(reply.body)).into_response()
}

async fn setpoint(State(state): State<AppState>, body: Result<Json<SetpointBody>, axum::extract::rejection::JsonRejection>) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "Ungueltige Anfrage: JSON mit room, celsius und hold_min erwartet"}))).into_response(),
    };
    let intent = if body.clear { crate::intent::Intent::SetpointClear { room: body.room, source: body.source } } else { crate::intent::Intent::Setpoint { room: body.room, celsius: body.celsius, hold_min: body.hold_min, source: body.source } };
    manual_reply(state, intent).await
}

async fn setpoint_clear(State(state): State<AppState>, axum::extract::Query(q): axum::extract::Query<ClearQuery>) -> Response {
    manual_reply(state, crate::intent::Intent::SetpointClear { room: q.room, source: q.source }).await
}

async fn experiment_state(State(state): State<AppState>) -> Json<Value> {
    Json(state.commanded.lock().unwrap().messfahrt.view(now_ms()))
}

async fn experiment(State(state): State<AppState>, body: Result<Json<crate::experiment::Body>, axum::extract::rejection::JsonRejection>) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "Ungueltige Anfrage: JSON mit doors und source oder cancel erwartet"}))).into_response(),
    };
    let reply = crate::experiment::apply(&state, body, now_ms());
    let sink = state.sink.clone();
    if let Ok(Err(e)) = tokio::task::spawn_blocking(move || sink.flush().map(|_| ())).await {
        eprintln!("experiment flush: {e:#}");
    }
    state.boost.waker().notify_one();
    (reply.status, Json(reply.body)).into_response()
}

async fn setpoint_state(State(state): State<AppState>) -> Json<Value> {
    Json(crate::manual::view(&state, now_ms()))
}

async fn boost_state(State(state): State<AppState>) -> Json<Value> {
    let rooms: Vec<Value> = state.config.rooms.iter().filter(|r| !r.nodes.is_empty()).map(|r| json!({"room": r.name, "boost": state.boost.view(&r.name)})).collect();
    Json(json!({"summary": state.boost.summary(), "rooms": rooms}))
}

const LABEL_DEDUP_US: i64 = 35_000_000;

fn label_counts(state: &AppState, since_us: i64) -> anyhow::Result<HashMap<String, usize>> {
    use arrow::array::Array;
    state.sink.flush()?;
    let max_span_us = 2 * state.config.watchmatch.label_tolerance_s * 1_000_000;
    let mut rows: Vec<(i64, String)> = Vec::new();
    let batches = crate::context::read_raw(state.sink.root(), Table::Labels, None)?;
    let ids = |batch: &arrow::record_batch::RecordBatch, name: &str| crate::context::text_column(batch, name).ok().map(|c| (0..batch.num_rows()).map(|i| (!c.is_null(i)).then(|| c.value(i).to_string())).collect::<Vec<_>>());
    let voided: std::collections::HashSet<String> = batches.iter().filter_map(|b| ids(b, "voided_label_id")).flatten().flatten().collect();
    for batch in batches.iter() {
        let own = ids(batch, "label_id");
        let (from, to) = (crate::context::ts_column(batch, "from_ts")?, crate::context::ts_column(batch, "to_ts")?);
        let (room, source) = (crate::context::text_column(batch, "room")?, crate::context::text_column(batch, "source")?);
        let retroactive = |i: usize| !from.is_null(i) && !to.is_null(i) && to.value(i) - from.value(i) > max_span_us;
        rows.extend((0..batch.num_rows()).filter(|&i| source.value(i) == "watch" && !own.as_ref().and_then(|o| o[i].as_ref()).is_some_and(|id| voided.contains(id)) && !to.is_null(i) && to.value(i) >= since_us && !retroactive(i)).map(|i| (to.value(i), room.value(i).to_string())));
    }
    rows.sort();
    let mut last: HashMap<String, i64> = HashMap::new();
    let mut counts = HashMap::new();
    for (ts, room) in rows {
        if last.get(&room).is_none_or(|&t| ts - t > LABEL_DEDUP_US) {
            *counts.entry(room.clone()).or_insert(0) += 1;
            last.insert(room, ts);
        }
    }
    Ok(counts)
}

async fn labels_progress(State(state): State<AppState>) -> ApiResult {
    let cfg = &state.config.watchmatch;
    let since_us = cfg.labels_since.as_deref().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map_or(0, |t| t.timestamp_micros());
    let counts = label_counts(&state, since_us)?;
    let model_rooms = state.watchmatch.model_rooms();
    let rooms: Vec<Value> = state.config.rooms.iter().filter(|r| !r.nodes.is_empty() || r.name == "flur" || model_rooms.contains(&r.name)).map(|r| json!({"room": r.name, "n": counts.get(&r.name).copied().unwrap_or(0), "heatable": !r.nodes.is_empty()})).collect();
    let done = !rooms.is_empty() && rooms.iter().all(|r| r["n"].as_u64().unwrap_or(0) >= cfg.label_target as u64);
    Ok(Json(json!({"target": cfg.label_target, "since": cfg.labels_since, "rooms": rooms, "done": done})))
}

async fn label(State(state): State<AppState>, Json(body): Json<LabelBody>) -> ApiResult {
    let valid = (1..=32).contains(&body.label.len()) && body.label.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if !valid {
        return Err(ApiError::bad("label must match ^[a-z_]{1,32}$"));
    }
    if body.from > body.to || body.to - body.from > MAX_LABEL_SPAN_MS {
        return Err(ApiError::bad("range must satisfy from <= to and to - from <= 3600000"));
    }
    let labelled = state.storage.relabel(&body.device, body.from, body.to, &body.label)?;
    let heat = body.heat.unwrap_or(true);
    if heat {
        state.watchmatch.note_stay(&body.device, body.to.min(now_ms()), Some(&body.label), body.label_id.as_deref());
    }
    let row = Label { ts: lake::now_us(), from_ts: Some(body.from * 1000), to_ts: Some(body.to * 1000), room: body.label.clone(), source: "watch".into(), device: Some(body.device.clone()), heat: Some(heat), label_id: body.label_id.clone(), ..Default::default() };
    if let Err(e) = state.sink.append(row) {
        eprintln!("labels: {e}");
    }
    Ok(Json(json!({"labelled": labelled})))
}

async fn label_void(State(state): State<AppState>, Json(body): Json<VoidBody>) -> ApiResult {
    if body.label_id.is_empty() || body.label_id.len() > 64 {
        return Err(ApiError::bad("label_id must be 1..64 characters"));
    }
    let cleared = void_label_id(&state, &body.device, &body.label_id, body.ts.unwrap_or_else(now_ms));
    Ok(Json(json!({"voided": body.label_id, "stay_cleared": cleared})))
}

fn void_label_id(state: &AppState, device: &str, label_id: &str, ts_ms: i64) -> bool {
    let row = Label { ts: ts_ms.min(now_ms()) * 1000, room: String::new(), source: "void".into(), device: Some(device.into()), voided_label_id: Some(label_id.into()), ..Default::default() };
    if let Err(e) = state.sink.append(row) {
        eprintln!("labels: {e}");
    }
    let cleared = state.watchmatch.void_stay(device, label_id);
    let reverted = state.windows.lock().unwrap().void_label(label_id, now_ms());
    reverted.into_iter().for_each(|e| crate::rules::window_event(state, e));
    cleared
}

async fn window_label(State(state): State<AppState>, Json(body): Json<WindowLabelBody>) -> ApiResult {
    if !state.config.rooms.iter().any(|r| r.name == body.room) {
        return Err(ApiError::bad("room must be a configured room"));
    }
    if body.device.is_empty() || body.label_id.as_ref().is_some_and(|id| id.is_empty() || id.len() > 64) {
        return Err(ApiError::bad("device must not be empty and label_id must be 1..64 characters"));
    }
    let answer = WindowAnswer::resolve(body.answer, body.open)?;
    if body.via.as_deref().is_some_and(|v| !WINDOW_VIA.contains(&v)) {
        return Err(ApiError::bad("via must be notification, page, self, swipe, expiry, replaced or undo"));
    }
    if answer == WindowAnswer::Voided && body.prompt_id.is_none() && body.label_id.is_none() {
        return Err(ApiError::bad("a voided answer needs prompt_id or label_id"));
    }
    if let Some(id) = &body.label_id {
        let kind = if answer == WindowAnswer::Voided { "window_void" } else { "window_label" };
        if !state.storage.claim_id(&body.device, &format!("{kind}:{id}"))? {
            return Ok(Json(json!({"stored": 0, "duplicate": true})));
        }
    }
    let ts = body.ts.min(now_ms() + MAX_FUTURE_MS);
    let row = Label { ts: ts * 1000, room: body.room.clone(), source: "window".into(), device: Some(body.device.clone()), heat: Some(false), label_id: body.label_id.clone(), window_open: answer.open(), answer: Some(answer.as_str().into()), via: body.via.clone(), ..Default::default() };
    state.sink.append(row)?;
    match (answer, answer.open()) {
        (WindowAnswer::Voided, _) => {
            let earlier = body.prompt_id.as_deref().map(|p| state.windows.lock().unwrap().void_prompt(p)).unwrap_or_default();
            earlier.iter().chain(body.label_id.iter()).collect::<std::collections::BTreeSet<_>>().into_iter().for_each(|id| {
                void_label_id(&state, &body.device, id, ts);
            });
        }
        (_, Some(open)) => {
            let event = state.windows.lock().unwrap().label(&body.room, ts, open, body.prompt_id.as_deref(), body.label_id.as_deref(), now_ms());
            event.into_iter().for_each(|e| crate::rules::window_event(&state, e));
        }
        _ => {
            if let Some(p) = &body.prompt_id {
                state.windows.lock().unwrap().dismiss_prompt(p);
            }
        }
    }
    let open = state.windows.lock().unwrap().open_rooms();
    Ok(Json(json!({"stored": 1, "answer": answer.as_str(), "manual": body.prompt_id.is_none(), "window_open": open.iter().collect::<Vec<_>>()})))
}

#[derive(Deserialize)]
struct AmbientBody {
    source: String,
    ts: i64,
    readings: Vec<AmbientReading>,
}

#[derive(Deserialize)]
struct AmbientReading {
    sensor: String,
    value: f64,
    unit: String,
}

const AMBIENT_SOURCES: [&str; 2] = ["minix", "br"];
const AMBIENT_MAX_READINGS: usize = 32;
const AMBIENT_FUTURE_MS: i64 = 86_400_000;
const AMBIENT_PAST_MS: i64 = 30 * 86_400_000;

async fn ambient(State(state): State<AppState>, Json(body): Json<AmbientBody>) -> ApiResult {
    if !AMBIENT_SOURCES.contains(&body.source.as_str()) {
        return Err(ApiError::bad("source must be minix or br"));
    }
    if body.readings.is_empty() || body.readings.len() > AMBIENT_MAX_READINGS {
        return Err(ApiError::bad("readings must hold 1..32 entries"));
    }
    let now = now_ms();
    if body.ts > now + AMBIENT_FUTURE_MS || body.ts < now - AMBIENT_PAST_MS {
        return Err(ApiError::bad("ts out of range"));
    }
    for r in &body.readings {
        let sensor_ok = (1..=16).contains(&r.sensor.len()) && r.sensor.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        let unit_ok = (1..=8).contains(&r.unit.len()) && r.unit.bytes().all(|b| b.is_ascii_alphanumeric());
        if !sensor_ok || !unit_ok || !r.value.is_finite() {
            return Err(ApiError::bad("reading needs sensor ^[a-z0-9_]{1,16}$, unit 1..8 alphanumeric characters and a finite value"));
        }
    }
    let rows: Vec<lake::Ambient> = body.readings.into_iter().map(|r| lake::Ambient { ts: body.ts * 1000, source: body.source.clone(), sensor: r.sensor, value: r.value, unit: r.unit }).collect();
    let stored = rows.len();
    state.sink.append_many(rows)?;
    Ok(Json(json!({"stored": stored})))
}

#[derive(Deserialize)]
struct UsageQuery {
    from: String,
    to: String,
}

async fn usage(State(state): State<AppState>, axum::extract::Query(q): axum::extract::Query<UsageQuery>) -> ApiResult {
    let parse = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| ApiError::bad("from and to must be YYYY-MM-DD"));
    let (from, to) = (parse(&q.from)?, parse(&q.to)?);
    if to < from || (to - from).num_days() > 92 {
        return Err(ApiError::bad("range must satisfy from <= to and at most 93 days"));
    }
    state.sink.flush()?;
    let root = state.sink.root().to_path_buf();
    let result = tokio::task::spawn_blocking(move || crate::report::usage_json(&root, from, to)).await.map_err(anyhow::Error::from)??;
    Ok(Json(result))
}

#[derive(Serialize, Deserialize)]
struct UpdateManifest {
    version_code: i64,
    version_name: String,
    sha256: String,
    size: u64,
}

static UPDATE_REJECT: Mutex<String> = Mutex::new(String::new());

fn update_verdict(reason: Option<String>) {
    let mut last = UPDATE_REJECT.lock().unwrap_or_else(|e| e.into_inner());
    match reason {
        Some(reason) if *last != reason => {
            eprintln!("watch update rejected: {reason}");
            *last = reason;
        }
        None => last.clear(),
        _ => {}
    }
}

fn check_update(json: &[u8], apk: &mut std::fs::File) -> Result<UpdateManifest, String> {
    use std::io::Read;
    let manifest: UpdateManifest = serde_json::from_slice(json).map_err(|e| format!("update.json: {e}"))?;
    let size = apk.metadata().map_err(|e| e.to_string())?.len();
    if size != manifest.size {
        return Err(format!("size {size} differs from update.json {}", manifest.size));
    }
    let (mut hasher, mut buf) = (Sha256::new(), vec![0u8; 64 * 1024]);
    loop {
        match apk.read(&mut buf).map_err(|e| e.to_string())? {
            0 => break,
            n => hasher.update(&buf[..n]),
        }
    }
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if !digest.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(format!("sha256 {digest} differs from update.json {}", manifest.sha256));
    }
    Ok(manifest)
}

fn verified_update(dir: &std::path::Path) -> Option<(UpdateManifest, std::fs::File)> {
    use std::io::Seek;
    let json = std::fs::read(dir.join("update.json")).ok()?;
    let mut apk = std::fs::File::open(dir.join("update.apk")).ok()?;
    let checked = check_update(&json, &mut apk).and_then(|m| apk.rewind().map(|_| m).map_err(|e| e.to_string()));
    update_verdict(checked.as_ref().err().cloned());
    checked.ok().map(|m| (m, apk))
}

async fn published_update(state: &AppState) -> Result<Option<(UpdateManifest, std::fs::File)>, ApiError> {
    let dir = std::path::PathBuf::from(&state.config.watch.update_dir);
    Ok(tokio::task::spawn_blocking(move || verified_update(&dir)).await.map_err(anyhow::Error::from)?)
}

async fn update_manifest(State(state): State<AppState>) -> Response {
    match published_update(&state).await {
        Ok(Some((manifest, _))) => Json(manifest).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => e.into_response(),
    }
}

async fn update_apk(State(state): State<AppState>) -> Response {
    let (manifest, file) = match published_update(&state).await {
        Ok(Some(published)) => published,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return e.into_response(),
    };
    let served = Event::now(kind::WATCH_UPDATE_SERVED, "watch").with_detail(json!({"version_code": manifest.version_code, "version_name": manifest.version_name, "size": manifest.size}));
    if let Err(e) = state.sink.append(served) {
        eprintln!("watch_update_served: {e}");
    }
    let file = tokio::fs::File::from_std(file);
    let stream = futures_util::stream::unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buf)), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    });
    let headers = [("content-type", "application/vnd.android.package-archive".to_string()), ("content-length", manifest.size.to_string())];
    (headers, axum::body::Body::from_stream(stream)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::control_step;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::NaiveDate;
    use http_body_util::BodyExt;
    use matter_controller::MockController;
    use std::path::Path;
    use tower::ServiceExt;

    const CONTRACT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract");
    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

    struct Harness {
        state: AppState,
        mock: Arc<MockController>,
        _dir: tempfile::TempDir,
    }

    fn harness(with_model: bool) -> Harness {
        harness_with(with_model, "away_guard_minutes = 0\n", "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n")
    }

    fn harness_with(with_model: bool, head: &str, rooms: &str) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "db_path = '{0}/live.duckdb'\nsnapshot_path = '{0}/out/snapshot.duckdb'\ndefault_setpoint = 18.0\n{head}{rooms}",
            dir.path().to_str().unwrap().replace('\\', "/")
        );
        let config = Config::parse(&toml).unwrap();
        let mock = Arc::new(MockController::new(1));
        mock.add_node(5, 19.0, 19.0);
        let boost = crate::boost::Boost::new(&config);
        let model = with_model.then(|| Arc::new(RoomModel::load(&Path::new(FIXTURES).join("room_model.onnx")).unwrap()));
        let sink = crate::lake::Sink::open(crate::lake::LakeConfig::new(dir.path().join("lake"))).unwrap();
        let status = crate::status::Status::new(crate::lake::now_us());
        let state = AppState {
        evidence: Default::default(),
            watchmatch: WatchMatch::new(&config.watchmatch, sink.clone(), status.clone()),
            storage: Arc::new(Storage::open(&config.db_path).unwrap()),
            sink: sink.clone(),
            latest: Default::default(),
            status: status.clone(),
            failsafe: crate::failsafe::Failsafe::new(&config.failsafe, None),
            config: Arc::new(config),
            model,
            controller: mock.clone(),
            windows: Default::default(),
            commanded: Default::default(),
            explorer: Arc::new(Mutex::new(crate::explore::Explorer::new(1))),
            tracker: Default::default(),
            presfilter: Default::default(),
            boost,
            room_model: Default::default(),
            batch_seq: Arc::new(AtomicU64::new(1)),
            devices: Default::default(),
            plans: Default::default(),
            assistant: Default::default(),
        };
        Harness { state, mock, _dir: dir }
    }

    async fn call(state: &AppState, method: &str, uri: &str, body: Option<String>) -> (StatusCode, Value) {
        let (status, mut value) = call_raw(state, method, uri, body).await;
        if let Some(map) = value.as_object_mut() {
            for key in ["probability", "rooms", "aps"].into_iter().filter(|_| uri.starts_with("/api/scan")) {
                map.remove(key);
            }
        }
        (status, value)
    }

    async fn call_raw(state: &AppState, method: &str, uri: &str, body: Option<String>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, Body::from))
            .unwrap();
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    fn scan_body() -> String {
        std::fs::read_to_string(format!("{CONTRACT}/scan_example.json")).unwrap()
    }

    fn scan_at(ts: i64, extra: Value) -> String {
        let mut v: Value = serde_json::from_str(&scan_body()).unwrap();
        v["ts"] = json!(ts);
        v.as_object_mut().unwrap().remove("id");
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v.to_string()
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{CONTRACT}/{name}")).unwrap()
    }

    fn update_harness(files: &[(&str, &[u8])]) -> (Harness, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let head = format!("away_guard_minutes = 0\n[watch]\nupdate_dir = '{}'\n", dir.path().to_str().unwrap().replace('\\', "/"));
        (harness_with(false, &head, "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n"), dir)
    }

    fn manifest_json(apk: &[u8], size: usize) -> String {
        let sha: String = Sha256::digest(apk).iter().map(|b| format!("{b:02x}")).collect();
        json!({"version_code": 30, "version_name": "4.0.1", "sha256": sha, "size": size}).to_string()
    }

    async fn get_bytes(state: &AppState, uri: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let response = router(state.clone()).oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        (status, headers, response.into_body().collect().await.unwrap().to_bytes().to_vec())
    }

    #[tokio::test]
    async fn watch_update_serves_manifest_and_streams_apk() {
        let apk: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let manifest = manifest_json(&apk, apk.len());
        let (h, _dir) = update_harness(&[("update.json", manifest.as_bytes()), ("update.apk", &apk)]);
        let (status, value) = call(&h.state, "GET", "/watch/update", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((value["version_code"].as_i64(), value["version_name"].as_str(), value["size"].as_u64()), (Some(30), Some("4.0.1"), Some(apk.len() as u64)));
        let (status, headers, body) = get_bytes(&h.state, "/watch/update.apk").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "application/vnd.android.package-archive");
        assert_eq!(headers["content-length"], apk.len().to_string());
        assert_eq!(body, apk);
    }

    #[tokio::test]
    async fn watch_update_apk_download_is_logged_but_manifest_is_not() {
        let apk: Vec<u8> = vec![7u8; 1000];
        let manifest = manifest_json(&apk, apk.len());
        let (h, _dir) = update_harness(&[("update.json", manifest.as_bytes()), ("update.apk", &apk)]);
        get_bytes(&h.state, "/watch/update").await;
        assert!(!some(&column(&lake_rows(&h, "events"), "kind")).iter().any(|k| k == "watch_update_served"));
        get_bytes(&h.state, "/watch/update.apk").await;
        let events = lake_rows(&h, "events");
        let kinds = some(&column(&events, "kind"));
        let at = kinds.iter().position(|k| k == "watch_update_served").unwrap();
        let detail: Value = serde_json::from_str(&some(&column(&events, "detail"))[at]).unwrap();
        assert_eq!((detail["version_code"].as_i64(), detail["version_name"].as_str(), detail["size"].as_u64()), (Some(30), Some("4.0.1"), Some(1000)));
    }

    #[tokio::test]
    async fn scan_app_version_lands_in_watch_state_detail() {
        let h = harness(false);
        let body = json!({"ts": now_ms(), "device": "pixel-watch", "label": "kueche", "app_version": "4.4.2", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]}).to_string();
        assert_eq!(call(&h.state, "POST", "/api/scan", Some(body)).await.0, StatusCode::OK);
        let events = lake_rows(&h, "events");
        let at = some(&column(&events, "kind")).iter().position(|k| k == "watch_state").unwrap();
        let detail: Value = serde_json::from_str(&some(&column(&events, "detail"))[at]).unwrap();
        assert_eq!(detail["app"].as_str(), Some("4.4.2"));
    }

    #[tokio::test]
    async fn watch_update_missing_is_404() {
        let (h, _dir) = update_harness(&[]);
        assert_eq!(call(&h.state, "GET", "/watch/update", None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get_bytes(&h.state, "/watch/update.apk").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn watch_update_rejects_mismatched_sha_and_size() {
        let apk = b"apk bytes".to_vec();
        let wrong_sha = manifest_json(b"other bytes", apk.len());
        let (h, dir) = update_harness(&[("update.json", wrong_sha.as_bytes()), ("update.apk", &apk)]);
        assert_eq!(call(&h.state, "GET", "/watch/update", None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get_bytes(&h.state, "/watch/update.apk").await.0, StatusCode::NOT_FOUND);
        std::fs::write(dir.path().join("update.json"), manifest_json(&apk, apk.len() + 1)).unwrap();
        assert_eq!(call(&h.state, "GET", "/watch/update", None).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get_bytes(&h.state, "/watch/update.apk").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn heartbeat_stores_state_without_prediction() {
        let h = harness(true);
        let (status, body) = call(&h.state, "POST", "/api/scan", Some(fixture("heartbeat_example.json"))).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 0, "room": null})));
        assert_eq!((h.state.storage.count("scans").unwrap(), h.state.storage.count("predictions").unwrap(), h.state.storage.count("device_state").unwrap()), (0, 0, 1));
        let st = &h.state.storage.device_statuses().unwrap()[0];
        assert_eq!((st.motion, st.power, st.away), (Some(crate::storage::Motion::Still), Some(crate::storage::Power::Doze), false));
        let (status, _) = call(&h.state, "POST", "/api/scan", Some("{\"ts\":1,\"device\":\"w\",\"motion\":\"sideways\"}".into())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, body) = call(&h.state, "POST", "/api/scan", Some("{\"ts\":1,\"device\":\"w\"}".into())).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 0, "room": null})));
    }

    #[tokio::test]
    async fn batch_with_mixed_queued_scans() {
        let h = harness(true);
        let (status, body) = call(&h.state, "POST", "/api/scans", Some(fixture("batch_example.json"))).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 4, "accepted": 2, "duplicates": 0, "room": "wohnzimmer"})));
        assert_eq!((h.state.storage.count("scans").unwrap(), h.state.storage.count("predictions").unwrap(), h.state.storage.count("device_state").unwrap()), (4, 1, 2));
        let predictions = h.state.storage.last_predictions().unwrap();
        assert_eq!(predictions[0].ts, 1_761_580_800_000);
        let st = &h.state.storage.device_statuses().unwrap()[0];
        assert_eq!((st.state_ts, st.motion), (1_761_582_600_000, Some(crate::storage::Motion::Still)));
        let (status, body) = call(&h.state, "POST", "/api/scans", Some("{\"scans\":[]}".into())).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 0, "accepted": 0, "duplicates": 0, "room": null})));
    }

    #[tokio::test]
    async fn out_of_order_batch_keeps_latest_ts() {
        let h = harness(true);
        let newer = serde_json::from_str::<Value>(&scan_at(2_000, json!({"queued": true, "motion": "still"}))).unwrap();
        let older = serde_json::from_str::<Value>(&scan_at(1_000, json!({"queued": true, "motion": "moving"}))).unwrap();
        let (_, body) = call(&h.state, "POST", "/api/scans", Some(json!({"scans": [newer, older]}).to_string())).await;
        assert_eq!((body["stored"].clone(), body["room"].clone()), (json!(8), json!("wohnzimmer")));
        call(&h.state, "POST", "/api/scan", Some(scan_at(500, json!({"queued": true, "motion": "moving"})))).await;
        assert_eq!(h.state.storage.last_predictions().unwrap()[0].ts, 2_000);
        let st = &h.state.storage.device_statuses().unwrap()[0];
        assert_eq!((st.state_ts, st.motion), (2_000, Some(crate::storage::Motion::Still)));
    }

    #[tokio::test]
    async fn still_heartbeat_keeps_presence_and_away_goes_eco() {
        let h = harness_with(true, "away_guard_minutes = 0
occupancy_enter_min = 0
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let now = now_ms();
        let old = now - 3 * 3_600_000;
        call(&h.state, "POST", "/api/scan", Some(scan_at(old, json!({"motion": "still"})))).await;
        call(&h.state, "POST", "/api/scan", Some(json!({"ts": now, "device": "pixel-watch", "motion": "still", "power": "doze"}).to_string())).await;
        let boosted = control_step(&h.state, noon, now).await.unwrap();
        assert_eq!((boosted[0].setpoint, boosted[0].reason), (21.0, "occupied"));
        call(&h.state, "POST", "/api/scan", Some(json!({"ts": now + 1, "device": "pixel-watch", "motion": "moving", "away": true}).to_string())).await;
        let eco = control_step(&h.state, noon, now + 1).await.unwrap();
        assert_eq!((eco[0].setpoint, eco[0].reason), (18.0, "away"));
    }

    #[tokio::test]
    async fn scan_ingest_end_to_end() {
        let h = harness(true);
        let (status, body) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 4, "room": "wohnzimmer"})));
        assert_eq!(h.state.storage.count("scans").unwrap(), 4);
        assert_eq!(h.state.storage.count("predictions").unwrap(), 1);
        let (_, state) = call(&h.state, "GET", "/api/state", None).await;
        assert_eq!(state["devices"][0]["device"], "pixel-watch");
        assert_eq!(state["devices"][0]["room"], "wohnzimmer");
        assert_eq!(state["rooms"][0]["name"], "wohnzimmer");
        let (status, snap) = call(&h.state, "POST", "/api/snapshot", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(Path::new(snap["path"].as_str().unwrap()).exists());
        assert_eq!(call(&h.state, "GET", "/health", None).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn health_and_metrics_expose_node_status() {
        let h = harness(false);
        h.state.status.register_nodes([5]);
        h.state.status.subscription(5, crate::status::SubState::Subscribed, crate::lake::now_us());
        h.state.status.node_report(5, crate::lake::now_us());
        let (code, health) = call(&h.state, "GET", "/health", None).await;
        assert_eq!((code, health["status"].as_str(), health["nodes"][0]["node"].as_u64(), health["nodes"][0]["subscription"].as_str()), (StatusCode::OK, Some("ok"), Some(5), Some("subscribed")));
        assert!(health["nodes"][0]["last_report_age_s"].as_f64().unwrap() < 5.0);
        let response = router(h.state.clone()).oneshot(Request::builder().uri("/metrics").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/plain"));
        let text = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(text.contains("heatd_node_subscription{node=\"5\",state=\"subscribed\"} 1") && text.contains("heatd_node_reports_total{node=\"5\"} 1"), "{text}");
    }

    #[tokio::test]
    async fn node_health_reaches_state_health_metrics_and_the_scan_replies_as_alerts() {
        let h = harness(false);
        h.state.status.register_nodes([5]);
        let (_, quiet) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert!(quiet.get("alerts").is_none() && quiet.get("alert").is_none());
        h.state.status.update_health(5, |r| {
            r.state = crate::node_health::Health::Unreachable;
            r.since_us = crate::lake::now_us();
            r.attempts_total = 4;
            r.last_error = Some("no poll response".into());
        });
        let (_, scan) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!(scan["alerts"].as_array().unwrap().len(), 1);
        assert_eq!(scan["alert"], scan["alerts"][0]);
        assert!(scan["alert"]["id"].as_str().unwrap().starts_with("node_unreachable:5@") && scan["alert"]["title"].is_string() && scan["alert"]["text"].is_string());
        let (_, batch) = call(&h.state, "POST", "/api/scans", Some(fixture("batch_example.json"))).await;
        assert_eq!(batch["alerts"][0]["id"], scan["alert"]["id"]);
        let (_, state) = call(&h.state, "GET", "/api/state", None).await;
        let node = &state["rooms"][0]["nodes"][0];
        assert_eq!((node["health"]["state"].as_str(), node["health"]["attempts_total"].as_u64(), node["health"]["last_error"].as_str()), (Some("unreachable"), Some(4), Some("no poll response")));
        assert_eq!(state["alerts"].as_array().unwrap().len(), 1);
        let (_, health) = call(&h.state, "GET", "/health", None).await;
        assert_eq!((health["status"].as_str(), health["nodes"][0]["health"]["state"].as_str()), (Some("degraded"), Some("unreachable")));
        let text = String::from_utf8(router(h.state.clone()).oneshot(Request::builder().uri("/metrics").body(Body::empty()).unwrap()).await.unwrap().into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(text.contains("heatd_node_health{node=\"5\",state=\"unreachable\"} 3") && text.contains("heatd_node_recovery_attempts_total{node=\"5\"} 4") && text.contains("heatd_node_alert{node=\"5\",kind=\"unreachable\"} 1"), "{text}");
        h.state.status.update_health(5, |r| r.state = crate::node_health::Health::Ok);
        let (_, gone) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert!(gone.get("alerts").is_none() && gone.get("alert").is_none());
    }

    #[tokio::test]
    async fn state_and_health_mark_old_values_stale_but_keep_them_visible() {
        let h = harness(false);
        h.state.status.set_stale_after(h.state.config.stale.after_s);
        h.state.status.register_nodes([5]);
        let (now, hour) = (now_ms(), 3_600_000);
        h.state.latest.update(5, "local_temperature", 19.5, now - 13 * hour);
        h.state.latest.update(5, "occupied_heating_setpoint", 20.0, now - 13 * hour);
        h.state.status.node_report(5, (now - 13 * hour) * 1000);
        let (_, state) = call(&h.state, "GET", "/api/state", None).await;
        let node = &state["rooms"][0]["nodes"][0];
        assert_eq!((node["local_temperature"].as_f64(), node["occupied_heating_setpoint"].as_f64(), node["stale"].as_bool()), (Some(19.5), Some(20.0), Some(true)));
        assert!((node["local_temperature_age_s"].as_f64().unwrap() - 46_800.0).abs() < 5.0);
        assert!(node["occupied_heating_setpoint_age_s"].as_f64().unwrap() > 46_000.0 && node["system_mode_age_s"].is_null());
        let (_, health) = call(&h.state, "GET", "/health", None).await;
        assert_eq!(health["nodes"][0]["stale"].as_bool(), Some(true));
        let text = String::from_utf8(router(h.state.clone()).oneshot(Request::builder().uri("/metrics").body(Body::empty()).unwrap()).await.unwrap().into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(text.contains("heatd_node_stale{node=\"5\"} 1") && text.contains("heatd_reading_age_seconds{node=\"5\",attribute=\"local_temperature\"} 4"), "{text}");
        h.state.latest.update(5, "local_temperature", 20.1, now_ms());
        let (_, state) = call(&h.state, "GET", "/api/state", None).await;
        let node = &state["rooms"][0]["nodes"][0];
        assert_eq!((node["stale"].as_bool(), node["local_temperature"].as_f64()), (Some(false), Some(20.1)));
    }

    #[tokio::test]
    async fn scan_reply_carries_attribution() {
        let h = harness(true);
        let (_, body) = call_raw(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert!(body["probability"].as_f64().unwrap() > 0.9);
        let rooms = body["rooms"].as_array().unwrap();
        assert_eq!(rooms.len(), 3);
        assert_eq!(rooms[0]["room"], "wohnzimmer");
        let sum: f64 = rooms[0]["parts"].as_array().unwrap().iter().map(|p| p["share"].as_f64().unwrap()).sum();
        assert!((sum - rooms[0]["p"].as_f64().unwrap()).abs() < 1e-6);
        let aps: Vec<&str> = body["aps"].as_array().unwrap().iter().map(|a| a["bssid"].as_str().unwrap()).collect();
        assert_eq!(aps[0], "aa:bb:cc:00:00:01");
        assert!(!aps.contains(&"aa:bb:cc:00:00:99"));
        let (_, batch) = call_raw(&h.state, "POST", "/api/scans", Some(fixture("batch_example.json"))).await;
        assert_eq!(batch["rooms"].as_array().unwrap().len(), 3);
        assert!(!batch["aps"].as_array().unwrap().is_empty());
        let (_, heartbeat) = call_raw(&h.state, "POST", "/api/scan", Some(fixture("heartbeat_example.json"))).await;
        assert_eq!((heartbeat["probability"].clone(), heartbeat["rooms"].clone(), heartbeat["aps"].clone()), (Value::Null, json!([]), json!([])));
        let bare = harness(false);
        let (_, none) = call_raw(&bare.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!((none["probability"].clone(), none["rooms"].clone(), none["aps"].clone()), (Value::Null, json!([]), json!([])));
    }

    #[tokio::test]
    async fn scan_without_model_has_null_room() {
        let h = harness(false);
        let (status, body) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 4, "room": null})));
        assert_eq!(h.state.storage.count("predictions").unwrap(), 0);
        let (status, _) = call(&h.state, "POST", "/api/scan", Some("{\"nope\":1}".into())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn control_loop_commands_mock_and_respects_hysteresis() {
        let h = harness_with(true, "away_guard_minutes = 0
occupancy_enter_min = 0
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let first = control_step(&h.state, noon, 1_000).await.unwrap();
        assert_eq!((first.len(), first[0].setpoint, first[0].reason), (1, 18.0, "default"));
        assert!(control_step(&h.state, noon, 2_000).await.unwrap().is_empty());
        call(&h.state, "POST", "/api/window", Some("{\"room\":\"wohnzimmer\",\"open\":true}".into())).await;
        let frost = control_step(&h.state, noon, 3_000).await.unwrap();
        assert_eq!((frost[0].setpoint, frost[0].reason), (7.5, "window_open"));
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0), (5, 7.5)]);
        assert_eq!(h.state.storage.last_setpoints().unwrap()[0].reason, "window_open");
        call(&h.state, "POST", "/api/scan", Some(scan_at(now_ms(), json!({})))).await;
        call(&h.state, "POST", "/api/window", Some("{\"room\":\"wohnzimmer\",\"open\":false}".into())).await;
        let boosted = control_step(&h.state, noon, now_ms()).await.unwrap();
        assert_eq!((boosted[0].setpoint, boosted[0].reason), (21.0, "occupied"));
    }

    #[tokio::test]
    async fn duplicate_single_is_accepted_but_stored_once() {
        let h = harness(true);
        let first = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!(first.1, json!({"stored": 4, "room": "wohnzimmer"}));
        let (status, body) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 0, "room": "wohnzimmer", "duplicate": true})));
        assert_eq!((h.state.storage.count("scans").unwrap(), h.state.storage.count("predictions").unwrap(), h.state.storage.count("device_state").unwrap()), (4, 1, 1));
        let other = scan_at(1_761_580_800_000, json!({"id": "pixel-watch-000124"}));
        assert_eq!(call(&h.state, "POST", "/api/scan", Some(other)).await.1["stored"], 4);
        let mut elsewhere: Value = serde_json::from_str(&scan_body()).unwrap();
        elsewhere["device"] = json!("other-watch");
        assert_eq!(call(&h.state, "POST", "/api/scan", Some(elsewhere.to_string())).await.1["stored"], 4);
        assert_eq!(h.state.storage.count("ingest_ids").unwrap(), 3);
    }

    #[tokio::test]
    async fn duplicate_within_batch_and_whole_batch_retry() {
        let h = harness(true);
        let a = serde_json::from_str::<Value>(&scan_at(2_000, json!({"id": "w-1"}))).unwrap();
        let b = serde_json::from_str::<Value>(&scan_at(3_000, json!({"id": "w-2", "aps": []}))).unwrap();
        let batch = json!({"scans": [a.clone(), a.clone(), b]}).to_string();
        let (_, body) = call(&h.state, "POST", "/api/scans", Some(batch.clone())).await;
        assert_eq!(body, json!({"stored": 4, "accepted": 3, "duplicates": 1, "room": "wohnzimmer"}));
        let counts = |h: &Harness| (h.state.storage.count("scans").unwrap(), h.state.storage.count("predictions").unwrap(), h.state.storage.count("device_state").unwrap());
        assert_eq!(counts(&h), (4, 1, 2));
        let (_, body) = call(&h.state, "POST", "/api/scans", Some(batch)).await;
        assert_eq!(body, json!({"stored": 0, "accepted": 3, "duplicates": 3, "room": "wohnzimmer"}));
        assert_eq!(counts(&h), (4, 1, 2));
        let (_, body) = call(&h.state, "POST", "/api/scans", Some(fixture("batch_example.json"))).await;
        assert_eq!(body["duplicates"], 0);
        let (_, body) = call(&h.state, "POST", "/api/scans", Some(fixture("batch_example.json"))).await;
        assert_eq!((body["stored"].clone(), body["duplicates"].clone()), (json!(0), json!(2)));
    }

    #[tokio::test]
    async fn future_ts_is_clamped_to_received_at() {
        let h = harness(true);
        let before = now_ms();
        call(&h.state, "POST", "/api/scan", Some(scan_at(before + 600_000, json!({"motion": "still"})))).await;
        let after = now_ms();
        let st = &h.state.storage.device_statuses().unwrap()[0];
        assert!(st.state_ts >= before && st.state_ts <= after, "{}", st.state_ts);
        let p = &h.state.storage.last_predictions().unwrap()[0];
        assert!(p.ts >= before && p.ts <= after);
        call(&h.state, "POST", "/api/scan", Some(scan_at(after + 120_000, json!({"motion": "still"})))).await;
        let st = &h.state.storage.device_statuses().unwrap()[0];
        assert!(st.state_ts > after + 100_000);
    }

    fn label_body(device: &str, from: i64, to: i64, label: &str) -> Option<String> {
        Some(json!({"device": device, "from": from, "to": to, "label": label}).to_string())
    }

    #[tokio::test]
    async fn label_progress_counts_since_collapses_duplicates_and_reports_done() {
        let since = now_ms() - 3_600_000;
        let iso = chrono::DateTime::from_timestamp_millis(since).unwrap().to_rfc3339();
        let h = harness_with(false, "away_guard_minutes = 0
", &format!("[[rooms]]
name = 'wohnzimmer'
nodes = [5]
[[rooms]]
name = 'bad'
nodes = [7]
[[rooms]]
name = 'flur'
[[rooms]]
name = 'diele'
[watchmatch]
labels_since = '{iso}'
label_target = 2
"));
        let (status, body) = call(&h.state, "GET", "/api/labels/progress", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((body["target"].clone(), body["since"].clone(), body["done"].clone()), (json!(2), json!(iso), json!(false)));
        assert_eq!(body["rooms"], json!([{"room": "wohnzimmer", "n": 0, "heatable": true}, {"room": "bad", "n": 0, "heatable": true}, {"room": "flur", "n": 0, "heatable": false}]));
        for (offset, room) in [(-60_000, "bad"), (1_000, "bad"), (2_000, "bad"), (50_000, "bad"), (1_000, "wohnzimmer"), (20_000, "flur"), (30_000, "diele")] {
            call(&h.state, "POST", "/watch/label", label_body("pixel-watch", since + offset - 1_000, since + offset + 1_000, room)).await;
        }
        let (_, body) = call(&h.state, "GET", "/api/labels/progress", None).await;
        assert_eq!(body["rooms"], json!([{"room": "wohnzimmer", "n": 1, "heatable": true}, {"room": "bad", "n": 2, "heatable": true}, {"room": "flur", "n": 1, "heatable": false}]));
        assert_eq!(body["done"], json!(false));
        for (offset, room) in [(40_000, "wohnzimmer"), (60_000, "flur")] {
            call(&h.state, "POST", "/watch/label", label_body("pixel-watch", since + offset - 1_000, since + offset + 1_000, room)).await;
        }
        let (_, body) = call(&h.state, "GET", "/api/labels/progress", None).await;
        assert_eq!(body["done"], json!(true));
    }

    #[tokio::test]
    async fn void_hides_label_from_progress_and_clears_only_its_own_stay() {
        let since = now_ms() - 3_600_000;
        let iso = chrono::DateTime::from_timestamp_millis(since).unwrap().to_rfc3339();
        let h = harness_with(false, "away_guard_minutes = 0
", &format!("[[rooms]]
name = 'bad'
nodes = [7]
[watchmatch]
labels_since = '{iso}'
"));
        let tap = |id: &str, at: i64| Some(json!({"device": "pixel-watch", "from": at - 1_000, "to": at + 1_000, "label": "bad", "label_id": id}).to_string());
        let progress = || call(&h.state, "GET", "/api/labels/progress", None);
        let stay = || h.state.watchmatch.stay().map(|s| s.1);
        call(&h.state, "POST", "/watch/label", tap("a", since + 1_000)).await;
        call(&h.state, "POST", "/watch/label", tap("b", since + 100_000)).await;
        assert_eq!((progress().await.1["rooms"][0]["n"].clone(), stay()), (json!(2), Some("bad".to_string())));
        let (status, body) = call(&h.state, "POST", "/watch/label/void", Some(json!({"device": "pixel-watch", "label_id": "a", "ts": since + 2_000}).to_string())).await;
        assert_eq!((status, body["stay_cleared"].clone()), (StatusCode::OK, json!(false)));
        assert_eq!((progress().await.1["rooms"][0]["n"].clone(), stay()), (json!(1), Some("bad".to_string())));
        let (status, body) = call(&h.state, "POST", "/api/label/void", Some(json!({"device": "pixel-watch", "label_id": "b"}).to_string())).await;
        assert_eq!((status, body["stay_cleared"].clone()), (StatusCode::OK, json!(true)));
        assert_eq!((progress().await.1["rooms"][0]["n"].clone(), stay()), (json!(0), None));
        let labels = lake_rows(&h, "labels");
        assert_eq!(some(&column(&labels, "label_id")), ["a", "b", "-", "-"]);
        assert_eq!(some(&column(&labels, "voided_label_id")), ["-", "-", "a", "b"]);
        assert_eq!(some(&column(&labels, "source")), ["watch", "watch", "void", "void"]);
        assert_eq!(call(&h.state, "POST", "/watch/label/void", Some(json!({"device": "pixel-watch", "label_id": ""}).to_string())).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn scan_embedded_label_id_is_stored_and_voidable() {
        let h = harness_with(false, "", "");
        let now = now_ms();
        call(&h.state, "POST", "/api/scan", Some(json!({"ts": now, "device": "pixel-watch", "label": "bad", "label_id": "x", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]}).to_string())).await;
        assert_eq!(h.state.watchmatch.stay().map(|s| s.1), Some("bad".to_string()));
        call(&h.state, "POST", "/api/label/void", Some(json!({"device": "pixel-watch", "label_id": "x"}).to_string())).await;
        assert!(h.state.watchmatch.stay().is_none());
        assert_eq!(some(&column(&lake_rows(&h, "labels"), "label_id"))[0], "x");
    }

    #[tokio::test]
    async fn label_progress_counts_one_per_tap_on_to_ts_and_ignores_retroactive_ranges() {
        let now = now_ms();
        let iso = chrono::DateTime::from_timestamp_millis(now - 3_600_000).unwrap().to_rfc3339();
        let h = harness_with(false, "away_guard_minutes = 0
", &format!("[[rooms]]
name = 'bad'
nodes = [7]
[[rooms]]
name = 'flur'
nodes = [8]
[watchmatch]
labels_since = '{iso}'
label_target = 2
"));
        let tap = |room: &str, at: i64, half: i64| call(&h.state, "POST", "/watch/label", label_body("pixel-watch", at - half, at + half, room));
        tap("bad", now - 1_800_000, 1_000).await;
        tap("bad", now - 1_800_000 + 20_000, 1_000).await;
        tap("bad", now - 1_800_000 + 25_000, 1_000).await;
        tap("bad", now - 1_000_000, 1_000).await;
        tap("flur", now - 900_000, 100_000).await;
        tap("flur", now - 800_000, 1_000).await;
        tap("flur", now - 7_200_000, 1_000).await;
        let (_, body) = call(&h.state, "GET", "/api/labels/progress", None).await;
        assert_eq!(body["rooms"], json!([{"room": "bad", "n": 2, "heatable": true}, {"room": "flur", "n": 1, "heatable": true}]));
    }

    #[tokio::test]
    async fn heat_false_labels_are_stored_but_never_occupy_or_bypass() {
        let h = stay_harness();
        let now = now_ms();
        let heat_off = |extra: Value| {
            let mut v = json!({"device": "pixel-watch", "heat": false});
            extra.as_object().unwrap().iter().for_each(|(k, x)| v[k] = x.clone());
            v.to_string()
        };
        assert_eq!(call(&h.state, "POST", "/api/label", Some(heat_off(json!({"from": now - 2_000, "to": now, "label": "wohnzimmer"})))).await.0, StatusCode::OK);
        assert_eq!(call(&h.state, "POST", "/watch/label", Some(heat_off(json!({"from": now - 2_000, "to": now, "room": "wohnzimmer"})))).await.0, StatusCode::OK);
        call(&h.state, "POST", "/api/scan", Some(heat_off(json!({"ts": now, "label": "wohnzimmer", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]})))).await;
        assert!(h.state.watchmatch.stay().is_none());
        assert_eq!(wanted(&h, now)[0].2, "default");
        let labels = lake_rows(&h, "labels");
        assert_eq!(some(&column(&labels, "heat")), vec!["false".to_string(); 3]);
        call(&h.state, "POST", "/api/label", label_body("pixel-watch", now - 2_000, now, "wohnzimmer")).await;
        assert_eq!(wanted(&h, now)[0].2, "occupied");
        assert_eq!(some(&column(&lake_rows(&h, "labels"), "heat"))[3], "true");
    }

    #[tokio::test]
    async fn anchor_scans_land_in_watch_raw_and_touch_nothing_else() {
        let head = format!("away_guard_minutes = 0
[watchmatch]
enabled = true
model_dir = '{}'
scan_fresh_s = 600
anchor_devices = ['minix-anchor']
", fixture_models().replace('\\', "/"));
        let h = harness_with(false, &head, "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
[[rooms]]
name = 'schlafzimmer'
nodes = [6]
");
        let now = now_ms();
        let aps = json!([{"bssid": "aa:bb:cc:00:00:01", "rssi": -40, "freq": 2437}]);
        let (status, body) = call(&h.state, "POST", "/api/scan", Some(json!({"ts": now, "device": "minix-anchor", "label": "wohnzimmer", "id": "a-1", "aps": aps}).to_string())).await;
        assert_eq!((status, body["stored"].clone()), (StatusCode::OK, json!(1)));
        assert_eq!(call(&h.state, "POST", "/api/scan", Some(json!({"ts": now, "device": "minix-anchor", "id": "a-1", "aps": aps}).to_string())).await.1["duplicate"], json!(true));
        let mut long = long_body(77, now + 1000, [-40, -60, -90]);
        long["device"] = json!("minix-anchor");
        long["label"] = json!("wohnzimmer");
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(long.to_string())).await.1["anchor"], json!(true));
        let short = json!({"device": "minix-anchor", "ts": now + 2000, "measurements": [{"sender": "aa:bb:cc:00:00:02", "rssi": -55}]});
        assert!(call(&h.state, "POST", "/watch/measurement", Some(short.to_string())).await.1.get("match").is_none());
        let raw = lake_rows(&h, "watch_raw");
        assert_eq!(some(&column(&raw, "device")).iter().filter(|d| *d == "minix-anchor").count(), raw.iter().map(|b| b.num_rows()).sum::<usize>());
        assert!(raw.iter().map(|b| b.num_rows()).sum::<usize>() >= 8);
        assert!(lake_rows(&h, "watch_inference").is_empty() && lake_rows(&h, "labels").is_empty());
        assert!(h.state.storage.device_statuses().unwrap().is_empty() && h.state.storage.last_predictions().unwrap().is_empty());
        assert_eq!(h.state.storage.count("scans").unwrap(), 0);
        assert!(h.state.watchmatch.stay().is_none() && h.state.watchmatch.effective(now_ms()).unwrap().is_none());
        assert!(!h.state.tracker.lock().unwrap().confirmed("minix-anchor"));
    }

    #[tokio::test]
    async fn label_relabels_range_overwrites_and_is_idempotent() {
        let h = harness(true);
        for ts in [1_000_000, 1_500_000, 3_000_000] {
            call(&h.state, "POST", "/api/scan", Some(scan_at(ts, json!({"label": null})))).await;
        }
        let mut other: Value = serde_json::from_str(&scan_at(1_200_000, json!({"label": null}))).unwrap();
        other["device"] = json!("other-watch");
        call(&h.state, "POST", "/api/scan", Some(other.to_string())).await;
        let (status, body) = call(&h.state, "POST", "/api/label", label_body("pixel-watch", 1_000_000, 1_500_000, "bad")).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"labelled": 2})));
        let again = call(&h.state, "POST", "/api/label", label_body("pixel-watch", 1_000_000, 1_500_000, "bad")).await;
        assert_eq!(again.1, json!({"labelled": 2}));
        let (_, body) = call(&h.state, "POST", "/api/label", label_body("pixel-watch", 1_500_000, 1_500_000, "flur")).await;
        assert_eq!(body, json!({"labelled": 1}));
        let labels = |device: &str| h.state.storage.scan_labels(device).unwrap();
        assert_eq!(
            labels("pixel-watch"),
            vec![(1_000_000, Some("bad".to_string())), (1_500_000, Some("flur".to_string())), (3_000_000, None)]
        );
        assert_eq!(labels("other-watch"), vec![(1_200_000, None)]);
    }

    #[tokio::test]
    async fn label_rejects_bad_input() {
        let h = harness(true);
        for bad in [label_body("pixel-watch", 0, 10, "Bad"), label_body("pixel-watch", 0, 10, ""), label_body("pixel-watch", 0, 10, &"a".repeat(33)), label_body("pixel-watch", 0, 10, "a-b"), label_body("pixel-watch", 10, 0, "bad"), label_body("pixel-watch", 0, 3_600_001, "bad")] {
            let (status, body) = call(&h.state, "POST", "/api/label", bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body["error"].is_string());
        }
        assert_eq!(call(&h.state, "POST", "/api/label", label_body("pixel-watch", 0, 3_600_000, "bad")).await.0, StatusCode::OK);
    }

    fn lake_rows(h: &Harness, table: &str) -> Vec<arrow::record_batch::RecordBatch> {
        h.state.sink.flush().unwrap();
        let dir = h._dir.path().join("lake/raw").join(table);
        let mut files: Vec<_> = std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        files.sort();
        files.iter().flat_map(|f| lake::load_stream(f).unwrap().batches).collect()
    }

    fn column(batches: &[arrow::record_batch::RecordBatch], name: &str) -> Vec<Option<String>> {
        use arrow::array::{Array, StringArray};
        batches
            .iter()
            .flat_map(|b| {
                let (parent, field) = name.split_once('.').unwrap_or(("", name));
                let col = if parent.is_empty() { b.column_by_name(field).unwrap().clone() } else { b.column_by_name(parent).unwrap().as_any().downcast_ref::<arrow::array::StructArray>().unwrap().column_by_name(field).unwrap().clone() };
                let col = if matches!(col.data_type(), arrow::datatypes::DataType::Timestamp(..)) { arrow::compute::cast(&col, &arrow::datatypes::DataType::Int64).unwrap() } else { col };
                let text = arrow::compute::cast(&col, &arrow::datatypes::DataType::Utf8).unwrap();
                let text = text.as_any().downcast_ref::<StringArray>().unwrap();
                (0..text.len()).map(|i| (!text.is_null(i)).then(|| text.value(i).to_string())).collect::<Vec<_>>()
            })
            .collect()
    }

    fn some(v: &[Option<String>]) -> Vec<String> {
        v.iter().map(|s| s.clone().unwrap_or_else(|| "-".into())).collect()
    }

    fn rooms_config(extra_room: &str) -> Harness {
        harness_with(false, "", &format!("[[rooms]]\nname = 'a'\nnodes = [5]\n[[rooms]]\nname = 'b'\nnodes = [6]\n{extra_room}"))
    }

    #[tokio::test]
    async fn decision_is_persisted_before_write_and_followed_by_result_row() {
        let h = harness(false);
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        control_step(&h.state, noon, 1_700_000_000_000).await.unwrap();
        let d = lake_rows(&h, "decisions");
        assert_eq!((some(&column(&d, "rule")), some(&column(&d, "applied")), some(&column(&d, "proposed"))), (vec!["schedule".to_string(); 2], vec!["false".to_string(), "true".into()], vec!["true".to_string(); 2]));
        assert_eq!(some(&column(&d, "setpoint_new")), vec!["18.0".to_string(); 2]);
        assert_eq!(some(&column(&d, "room")), vec!["wohnzimmer".to_string(); 2]);
        assert_eq!(some(&column(&d, "exploration")), vec!["false".to_string(); 2]);
        assert_eq!(some(&column(&d, "inputs.occupancy")), vec!["unknown".to_string(); 2]);
        assert_eq!(some(&column(&d, "inputs.schedule_setpoint")), vec!["18.0".to_string(); 2]);
        assert_eq!(some(&column(&d, "inputs.frost_setpoint")), vec!["7.0".to_string(); 2]);
        assert_eq!(some(&column(&d, "commit")), vec![lake::COMMIT.to_string(); 2]);
        let extra = column(&d, "inputs.extra");
        assert!(extra[0].as_ref().unwrap().contains("\"proposal\"") && extra[1].as_ref().unwrap().contains("\"result\""));
        control_step(&h.state, noon, 1_700_000_060_000).await.unwrap();
        assert_eq!(column(&lake_rows(&h, "decisions"), "rule").len(), 2);
    }

    #[tokio::test]
    async fn failed_write_is_logged_and_does_not_abort_other_rooms() {
        let h = rooms_config("");
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let written = control_step(&h.state, noon, 1_000).await.unwrap();
        assert_eq!(written.iter().map(|w| w.node).collect::<Vec<_>>(), vec![5]);
        let d = lake_rows(&h, "decisions");
        let by_node: Vec<(String, String)> = some(&column(&d, "node")).into_iter().zip(some(&column(&d, "applied"))).collect();
        assert_eq!(by_node, vec![("5".into(), "false".into()), ("5".into(), "true".into()), ("6".into(), "false".into()), ("6".into(), "false".into())]);
        assert!(column(&d, "inputs.extra")[3].as_ref().unwrap().contains("error"));
        assert!(h.state.commanded.lock().unwrap().target(6).is_none());
        let retried = control_step(&h.state, noon, 2_000).await.unwrap();
        assert!(retried.is_empty());
    }

    #[tokio::test]
    async fn sink_failure_does_not_abort_tick() {
        let mut h = rooms_config("");
        h.mock.add_node(6, 19.0, 19.0);
        h.state.sink = lake::Sink::open(lake::LakeConfig { flush_rows: 1, ..lake::LakeConfig::new(h._dir.path().join("broken")) }).unwrap();
        std::fs::remove_dir_all(h._dir.path().join("broken/raw/decisions")).unwrap();
        std::fs::write(h._dir.path().join("broken/raw/decisions"), b"not a dir").unwrap();
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let written = control_step(&h.state, noon, 1_000).await.unwrap();
        assert_eq!(written.len(), 2);
    }

    fn explore_room() -> &'static str {
        "[rooms.exploration]\nenabled = true\np_per_day = 1.0\ncomfort_min = 16.0\ncomfort_max = 22.0\n"
    }

    fn three_rooms() -> Harness {
        let rooms = format!("[[rooms]]
name = 'a'
nodes = [5]
{0}[[rooms]]
name = 'b'
nodes = [6]
{0}blackout = [{{ from = '22:00', to = '07:00' }}]
[[rooms]]
name = 'c'
nodes = [7]
", explore_room());
        let h = harness_with(false, "exploration_seed = 11
", &rooms);
        h.mock.add_node(6, 19.0, 19.0);
        h.mock.add_node(7, 19.0, 19.0);
        h
    }

    #[tokio::test]
    async fn simulated_day_runs_marked_experiments_for_every_enabled_room() {
        let h = three_rooms();
        let start = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(0, 0, 0).unwrap();
        for m in (0..1440 + 240).step_by(10) {
            control_step(&h.state, start + chrono::Duration::minutes(m), 1_700_000_000_000 + m * 60_000).await.unwrap();
        }
        let e = lake_rows(&h, "events");
        let kinds = some(&column(&e, "kind"));
        let node = some(&column(&e, "node"));
        for n in ["5", "6"] {
            assert!(kinds.iter().zip(&node).any(|(k, x)| k == "experiment_start" && x == n), "node {n}");
        }
        assert!(!kinds.iter().zip(&node).any(|(k, x)| k.starts_with("experiment") && x == "7"));
        let ids = column(&e, "experiment_id");
        let first_day = |k: &str, i: &Option<String>| k == "experiment_start" && i.as_ref().is_some_and(|i| i.starts_with("exp-20251027"));
        let started: Vec<&String> = kinds.iter().zip(&ids).filter(|(k, i)| first_day(k, i)).filter_map(|(_, i)| i.as_ref()).collect();
        assert!(started.len() >= 2);
        for id in started {
            let closed = kinds.iter().zip(&ids).filter(|(k, i)| (*k == "experiment_end" || *k == "experiment_abort") && i.as_ref() == Some(id)).count();
            assert_eq!(closed, 1, "{id}");
        }
        assert!(kinds.iter().zip(&ids).all(|(k, i)| !k.starts_with("experiment") || i.is_some()));
        let d = lake_rows(&h, "decisions");
        let (explo, id, rule, new) = (column(&d, "exploration"), column(&d, "experiment_id"), column(&d, "rule"), column(&d, "setpoint_new"));
        let marked = (0..explo.len()).filter(|&i| explo[i].as_deref() == Some("true")).count();
        assert!(marked >= 4);
        for i in 0..explo.len() {
            assert_eq!(explo[i].as_deref() == Some("true"), id[i].is_some());
            assert_eq!(rule[i].as_deref() == Some("exploration"), id[i].is_some());
            assert!(new[i].as_ref().unwrap().parse::<f64>().unwrap() >= 7.0);
        }
        let room = column(&d, "room");
        assert!((0..explo.len()).all(|i| room[i].as_deref() != Some("c") || explo[i].as_deref() == Some("false")));
    }

    #[tokio::test]
    async fn window_open_prevents_experiments_and_manual_change_aborts_running() {
        let h = harness_with(false, "exploration_seed = 3\n", &format!("[[rooms]]\nname = 'a'\nnodes = [5]\n{}", explore_room()));
        let start = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(0, 0, 0).unwrap();
        call(&h.state, "POST", "/api/window", Some("{\"room\":\"a\",\"open\":true}".into())).await;
        for m in (0..1440).step_by(30) {
            control_step(&h.state, start + chrono::Duration::minutes(m), 1_700_000_000_000 + m * 60_000).await.unwrap();
        }
        assert!(!some(&column(&lake_rows(&h, "events"), "kind")).iter().any(|k| k == "experiment_start"));
        call(&h.state, "POST", "/api/window", Some("{\"room\":\"a\",\"open\":false}".into())).await;
        let mut m = 1440;
        while h.state.explorer.lock().unwrap().active_in("a").is_none() {
            control_step(&h.state, start + chrono::Duration::minutes(m), 1_700_000_000_000 + m * 60_000).await.unwrap();
            m += 10;
            assert!(m < 4000);
        }
        let report = matter_controller::AttributeReport { node: 5, endpoint: 1, attribute: "occupied_heating_setpoint".into(), value: 23.5 };
        crate::rules::on_report(&h.state, &report, false, 1_700_000_000_000 + m * 60_000);
        assert!(h.state.explorer.lock().unwrap().active_in("a").is_none());
        let e = lake_rows(&h, "events");
        let kinds = some(&column(&e, "kind"));
        assert_eq!(kinds.iter().filter(|k| *k == "experiment_abort").count(), 1);
        assert!(column(&e, "detail").iter().flatten().any(|d| d.contains("manual_override")));
        let d = lake_rows(&h, "decisions");
        let i = some(&column(&d, "rule")).iter().position(|r| r == "manual").unwrap();
        assert_eq!((column(&d, "setpoint_new")[i].clone(), column(&d, "applied")[i].clone(), column(&d, "proposed")[i].clone()), (Some("23.5".into()), Some("true".into()), Some("false".into())));
        assert!(column(&d, "experiment_id")[i].is_some());
        let l = lake_rows(&h, "labels");
        assert_eq!((some(&column(&l, "source")), some(&column(&l, "room"))), (vec!["override".to_string()], vec!["a".to_string()]));
    }

    #[tokio::test]
    async fn echo_of_own_write_and_first_report_are_not_manual() {
        let h = harness(false);
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let report = |value| matter_controller::AttributeReport { node: 5, endpoint: 1, attribute: "occupied_heating_setpoint".into(), value };
        crate::rules::on_report(&h.state, &report(19.0), false, 1_000);
        control_step(&h.state, noon, 2_000).await.unwrap();
        crate::rules::on_report(&h.state, &report(18.0), false, 2_001);
        assert!(!some(&column(&lake_rows(&h, "decisions"), "rule")).iter().any(|r| r == "manual"));
        crate::rules::on_report(&h.state, &report(20.0), false, 300_000);
        assert!(some(&column(&lake_rows(&h, "decisions"), "rule")).iter().any(|r| r == "manual"));
    }

    #[tokio::test]
    async fn the_echo_of_the_shutdown_failsafe_write_is_no_dial_change() {
        let h = harness(false);
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        control_step(&h.state, noon, 2_000).await.unwrap();
        h.state.commanded.lock().unwrap().test_sent(5, 20.0, 19.0, 1_000);
        crate::failsafe::shutdown(&h.state).await;
        let failsafe = h.state.config.failsafe.setpoint;
        crate::rules::on_report(&h.state, &setpoint_report(failsafe), false, now_ms() + 300_000);
        assert!(!some(&column(&lake_rows(&h, "decisions"), "rule")).iter().any(|r| r == "manual"));
        assert!(h.state.commanded.lock().unwrap().last_manual_ms().is_none());
    }

    fn setpoint_report(value: f64) -> matter_controller::AttributeReport {
        matter_controller::AttributeReport { node: 5, endpoint: 1, attribute: "occupied_heating_setpoint".into(), value }
    }

    async fn device_setpoint(h: &Harness) -> f64 {
        h.mock.read_thermostat(5).await.unwrap().occupied_heating_setpoint_c.unwrap()
    }

    #[tokio::test]
    async fn manual_change_is_held_for_exactly_the_hold_time_even_when_the_schedule_changes() {
        let schedule = "[[rooms.schedules]]
days = ['weekdays']
from = '13:00'
to = '14:00'
setpoint = 21.0
";
        let h = harness_with(false, "away_guard_minutes = 0
manual_hold_minutes = 60
", &format!("[[rooms]]
name = 'wohnzimmer'
nodes = [5]
{schedule}"));
        let monday = |h, m| NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(h, m, 0).unwrap();
        let t0 = 1_700_000_000_000;
        let min = 60_000;
        crate::rules::on_report(&h.state, &setpoint_report(19.0), false, t0 - min);
        control_step(&h.state, monday(12, 0), t0).await.unwrap();
        assert_eq!(device_setpoint(&h).await, 18.0);
        h.mock.write_heating_setpoint(5, 22.0).await.unwrap();
        crate::rules::on_report(&h.state, &setpoint_report(22.0), false, t0 + 5 * min);
        assert!(h.state.commanded.lock().unwrap().holding(&[5]));
        for m in 6..30 {
            control_step(&h.state, monday(12, m as u32), t0 + m * min).await.unwrap();
        }
        assert_eq!(device_setpoint(&h).await, 22.0);
        let rules = some(&column(&lake_rows(&h, "decisions"), "rule"));
        assert_eq!(rules.iter().filter(|r| *r == "manual").count(), 1);
        control_step(&h.state, monday(13, 0), t0 + 64 * min).await.unwrap();
        assert_eq!(device_setpoint(&h).await, 22.0);
        assert!(h.state.commanded.lock().unwrap().holding(&[5]));
        control_step(&h.state, monday(13, 1), t0 + 65 * min).await.unwrap();
        assert_eq!(device_setpoint(&h).await, 21.0);
        assert!(!h.state.commanded.lock().unwrap().holding(&[5]));
    }

    #[tokio::test]
    async fn manual_hold_expires_after_the_configured_time() {
        let h = harness_with(false, "manual_hold_minutes = 60
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let (t0, min) = (1_700_000_000_000, 60_000);
        crate::rules::on_report(&h.state, &setpoint_report(19.0), false, t0 - min);
        control_step(&h.state, noon, t0).await.unwrap();
        h.mock.write_heating_setpoint(5, 22.0).await.unwrap();
        crate::rules::on_report(&h.state, &setpoint_report(22.0), false, t0 + 5 * min);
        control_step(&h.state, noon, t0 + 64 * min).await.unwrap();
        assert_eq!(device_setpoint(&h).await, 22.0);
        control_step(&h.state, noon, t0 + 65 * min).await.unwrap();
        assert_eq!(device_setpoint(&h).await, 18.0);
    }

    #[tokio::test]
    async fn stale_reports_and_clamped_values_right_after_a_write_are_not_manual() {
        let h = harness(false);
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let t0 = 1_700_000_000_000;
        crate::rules::on_report(&h.state, &setpoint_report(19.0), false, t0 - 1_000);
        control_step(&h.state, noon, t0).await.unwrap();
        crate::rules::on_report(&h.state, &setpoint_report(19.0), true, t0 + 1_000);
        crate::rules::on_report(&h.state, &setpoint_report(18.5), false, t0 + 2_000);
        control_step(&h.state, noon, t0 + 60_000).await.unwrap();
        crate::rules::on_report(&h.state, &setpoint_report(21.0), true, t0 + 600_000);
        assert!(!h.state.commanded.lock().unwrap().holding(&[5]));
        assert!(!some(&column(&lake_rows(&h, "decisions"), "rule")).iter().any(|r| r == "manual"));
    }

    #[tokio::test]
    async fn watch_labels_and_state_in_scans_reach_the_lake() {
        let h = harness(false);
        let body = json!({"ts": now_ms(), "device": "pixel-watch", "label": "kueche", "motion": "still", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]}).to_string();
        call(&h.state, "POST", "/api/scan", Some(body)).await;
        let labels = lake_rows(&h, "labels");
        assert_eq!(some(&column(&labels, "room")), vec!["kueche".to_string()]);
        assert!(some(&column(&lake_rows(&h, "events"), "kind")).iter().any(|k| k == "watch_state"));
    }

    #[tokio::test]
    async fn away_needs_guard_then_sets_all_rooms_and_logs_presence_events() {
        let schedule = "[[rooms.schedules]]
days = ['weekdays']
from = '06:00'
to = '08:30'
setpoint = 21.0
";
        let h = harness_with(false, "", &format!("[[rooms]]
name = 'a'
nodes = [5]
{schedule}[[rooms]]
name = 'b'
nodes = [6]
{schedule}"));
        h.mock.add_node(6, 19.0, 19.0);
        let monday_7 = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(7, 0, 0).unwrap();
        let now = now_ms();
        let body = |ts: i64, away: bool, motion: &str| json!({"ts": ts, "device": "pixel-watch", "motion": motion, "away": away}).to_string();
        call(&h.state, "POST", "/api/scan", Some(body(now - 40 * 60_000, true, "moving"))).await;
        call(&h.state, "POST", "/api/scan", Some(body(now - 5 * 60_000, true, "still"))).await;
        let early = control_step(&h.state, monday_7, now - 30 * 60_000).await.unwrap();
        assert!(early.iter().all(|w| (w.setpoint, w.reason) == (21.0, "schedule")));
        let away = control_step(&h.state, monday_7, now).await.unwrap();
        assert_eq!(away.iter().map(|w| (w.setpoint, w.reason, w.rule)).collect::<Vec<_>>(), vec![(18.0, "away", "presence"); 2]);
        assert!([5, 6].iter().all(|n| h.state.commanded.lock().unwrap().target(*n) == Some(18.0)));
        let events = lake_rows(&h, "events");
        let kinds = some(&column(&events, "kind"));
        assert_eq!(kinds.iter().filter(|k| *k == "presence_leave").count(), 1);
        assert!(column(&events, "detail").iter().flatten().any(|d| d.contains("watch_wifi")));
        call(&h.state, "POST", "/api/scan", Some(body(now + 1, false, "moving"))).await;
        assert!(some(&column(&lake_rows(&h, "events"), "kind")).iter().any(|k| k == "presence_arrive"));
    }

    #[tokio::test]
    async fn a_backlog_delivered_at_home_still_logs_the_absence_with_its_true_times() {
        let h = harness_with(false, "", "[[rooms]]\nname = 'a'\nnodes = [5]\n");
        let now = now_ms();
        let body = |ts: i64, away: bool, motion: &str| json!({"ts": ts, "device": "pixel-watch", "motion": motion, "away": away}).to_string();
        for (ago, away, motion) in [(300, false, "still"), (290, true, "moving"), (200, true, "still"), (120, false, "moving")] {
            call(&h.state, "POST", "/api/scan", Some(body(now - ago * 60_000, away, motion))).await;
        }
        let events = lake_rows(&h, "events");
        let rows: Vec<(String, i64)> = some(&column(&events, "kind")).into_iter().zip(some(&column(&events, "ts")).into_iter().map(|t| t.parse::<i64>().unwrap())).filter(|(k, _)| k.starts_with("presence_")).collect();
        assert_eq!(rows, vec![("presence_leave".to_string(), (now - 290 * 60_000) * 1000), ("presence_arrive".to_string(), (now - 120 * 60_000) * 1000)]);
        call(&h.state, "POST", "/api/scan", Some(body(now - 100 * 60_000, true, "moving"))).await;
        call(&h.state, "POST", "/api/scan", Some(body(now - 95 * 60_000, false, "still"))).await;
        assert_eq!(some(&column(&lake_rows(&h, "events"), "kind")).iter().filter(|k| k.starts_with("presence_")).count(), 2, "a short trip under the guard is no absence");
    }

    fn extras(h: &Harness, why: &str) -> usize {
        some(&column(&lake_rows(h, "decisions"), "inputs.extra")).iter().filter(|e| e.contains(&format!("\"reason\":\"{why}\""))).count()
    }

    #[tokio::test]
    async fn occupied_needs_ten_minutes_and_holds_45_after_leaving() {
        let h = harness_with(true, "away_guard_minutes = 0
min_write_interval_min = 5
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let t0 = now_ms();
        call(&h.state, "POST", "/api/scan", Some(scan_at(t0, json!({})))).await;
        let at = |m: i64| t0 + m * 60_000;
        for m in 0..10 {
            control_step(&h.state, noon, at(m)).await.unwrap();
        }
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0)]);
        control_step(&h.state, noon, at(10)).await.unwrap();
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0), (5, 21.0)]);
        for m in 11..90 {
            control_step(&h.state, noon, at(m)).await.unwrap();
        }
        assert_eq!(device_setpoint(&h).await, 21.0);
        control_step(&h.state, noon, at(90)).await.unwrap();
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0), (5, 21.0), (5, 18.0)]);
        assert_eq!(extras(&h, "debounce"), 1);
        assert!(some(&column(&lake_rows(&h, "events"), "kind")).iter().any(|k| k == "occupancy_end"));
    }

    #[tokio::test]
    async fn debounce_compares_against_the_clamped_occupied_setpoint() {
        let h = harness_with(true, "away_guard_minutes = 0
occupied_setpoint = 30.0
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
[failsafe]
max_c = 25.0
");
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let t0 = now_ms();
        h.state.latest.update(5, "max_heat_setpoint_limit", 25.0, t0);
        h.state.latest.update(5, "occupied_heating_setpoint", 25.0, t0);
        call(&h.state, "POST", "/api/scan", Some(scan_at(t0, json!({})))).await;
        for m in 0..5 {
            control_step(&h.state, noon, t0 + m * 60_000).await.unwrap();
        }
        assert_eq!(extras(&h, "debounce"), 0);
    }

    #[tokio::test]
    async fn explicit_tap_occupies_immediately() {
        let h = harness(false);
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let now = now_ms();
        call(&h.state, "POST", "/api/label", label_body("pixel-watch", now - 1_000, now, "wohnzimmer")).await;
        control_step(&h.state, noon, now).await.unwrap();
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 21.0)]);
    }

    #[tokio::test]
    async fn second_change_within_the_interval_is_rate_limited_and_logged_once() {
        let h = harness_with(false, "", "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n[[rooms.schedules]]\ndays = ['weekdays']\nfrom = '12:05'\nto = '23:00'\nsetpoint = 21.0\n");
        let at = |m: u32| NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, m, 0).unwrap();
        let t0 = 1_700_000_000_000;
        for m in 0..15 {
            control_step(&h.state, at(m), t0 + m as i64 * 60_000).await.unwrap();
        }
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0)]);
        assert_eq!(extras(&h, "rate_limited"), 1);
        control_step(&h.state, at(15), t0 + 15 * 60_000).await.unwrap();
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0), (5, 21.0)]);
    }

    #[tokio::test]
    async fn deferred_raise_is_logged_once_and_exposed_in_state_and_metrics() {
        let h = harness_with(false, "raise_budget_per_hour = 1
min_write_interval_min = 0
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
[[rooms.schedules]]
days = ['weekdays']
from = '12:05'
to = '12:20'
setpoint = 20.0
[[rooms.schedules]]
days = ['weekdays']
from = '12:20'
to = '23:00'
setpoint = 21.0
");
        let at = |m: u32| NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, m, 0).unwrap();
        let t0 = now_ms();
        for m in 0..30 {
            control_step(&h.state, at(m), t0 + m as i64 * 60_000).await.unwrap();
        }
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0), (5, 20.0)]);
        assert_eq!(extras(&h, "raise_budget"), 1);
        assert!(some(&column(&lake_rows(&h, "decisions"), "inputs.extra")).iter().any(|e| e.contains("\"reason\":\"raise_budget\"") && e.contains("\"deferred\":true")));
        let (_, state) = call(&h.state, "GET", "/api/state", None).await;
        let budget = &state["rooms"][0]["raise_budget"];
        assert_eq!((budget["limit"].clone(), budget["used"].clone(), budget["deferred_setpoint"].clone()), (1.into(), 1.into(), 21.0.into()));
        assert!(budget["next_free_ts"].as_i64().is_some());
        let metrics = h.state.commanded.lock().unwrap().budget.metrics(&h.state.config.rooms, now_ms(), 1);
        assert!(metrics.contains("heatd_raise_deferred{room=\"wohnzimmer\"} 1") && metrics.contains("heatd_raises_deferred_total{room=\"wohnzimmer\"} 1"), "{metrics}");
    }

    #[tokio::test]
    async fn a_setpoint_changed_behind_heatds_back_is_rewritten_once_the_node_reports_it() {
        for subscription_after_outage in [false, true] {
            let h = harness_with(false, "away_guard_minutes = 0
[br_watchdog]
setpoint_c = 16.0
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
            let at = |m: u32| NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, m, 0).unwrap();
            let t0 = 1_700_000_000_000;
            crate::rules::on_report(&h.state, &setpoint_report(19.0), false, t0 - 1_000);
            control_step(&h.state, at(0), t0).await.unwrap();
            assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0)]);
            let later = t0 + 3_600_000;
            h.mock.write_heating_setpoint(5, 16.0).await.unwrap();
            crate::rules::on_report(&h.state, &setpoint_report(16.0), !subscription_after_outage, later);
            assert!(!h.state.commanded.lock().unwrap().holding(&[5]), "{subscription_after_outage}");
            control_step(&h.state, at(30), later + 60_000).await.unwrap();
            assert_eq!(h.mock.setpoint_writes().last(), Some(&(5, 18.0)), "{subscription_after_outage}");
            assert_eq!(device_setpoint(&h).await, 18.0);
        }
    }

    #[tokio::test]
    async fn a_failsafe_sized_value_without_a_reporting_gap_is_still_a_manual_change() {
        let h = harness_with(false, "away_guard_minutes = 0
[br_watchdog]
setpoint_c = 16.0
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        let at = |m: u32| NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, m, 0).unwrap();
        let t0 = 1_700_000_000_000;
        crate::rules::on_report(&h.state, &setpoint_report(19.0), false, t0 - 1_000);
        control_step(&h.state, at(0), t0).await.unwrap();
        for m in 1..=5 {
            crate::rules::on_report(&h.state, &setpoint_report(18.0), true, t0 + m * 60_000);
        }
        crate::rules::on_report(&h.state, &setpoint_report(16.0), false, t0 + 6 * 60_000);
        assert!(h.state.commanded.lock().unwrap().holding(&[5]));
    }

    #[tokio::test]
    async fn changes_below_the_deadband_are_not_written() {
        let h = harness_with(false, "", "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n[[rooms.schedules]]\ndays = ['weekdays']\nfrom = '12:05'\nto = '23:00'\nsetpoint = 18.5\n");
        let at = |m: u32| NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, m, 0).unwrap();
        let t0 = 1_700_000_000_000;
        control_step(&h.state, at(0), t0).await.unwrap();
        crate::rules::on_report(&h.state, &setpoint_report(18.3), true, t0 + 60_000);
        for m in [5, 20, 40] {
            control_step(&h.state, at(m), t0 + m as i64 * 60_000).await.unwrap();
        }
        assert_eq!(h.mock.setpoint_writes(), vec![(5, 18.0)]);
    }

    #[tokio::test]
    async fn watch_still_at_home_is_never_away() {
        let h = harness(false);
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let now = now_ms();
        for k in 0..6 {
            let body = json!({"ts": now - (6 - k) * 600_000, "device": "pixel-watch", "motion": "still", "away": true, "power": "doze"}).to_string();
            call(&h.state, "POST", "/api/scan", Some(body)).await;
        }
        let out = control_step(&h.state, noon, now).await.unwrap();
        assert!(out.iter().all(|w| w.reason != "away"));
        assert!(!some(&column(&lake_rows(&h, "events"), "kind")).iter().any(|k| k == "presence_leave"));
    }

    #[tokio::test]
    async fn watch_measurement_writes_watch_raw_with_derived_channel() {
        let h = harness(false);
        let body = json!({"device": "w", "ts": 1_761_580_800_000i64, "device_ts": 5, "id": "m-1", "batch_id": 77, "measurements": [
            {"sender": "AA:BB:CC:00:00:01", "rssi": -61, "freq": 2437}, {"sender": "aa:bb:cc:00:00:02", "rssi": -70, "freq": 5180}, {"sender": "aa:bb:cc:00:00:03", "rssi": -80, "channel": 9}]});
        let (status, resp) = call(&h.state, "POST", "/watch/measurement", Some(body.to_string())).await;
        assert_eq!((status, resp["stored"].clone(), resp["batch_id"].clone()), (StatusCode::OK, json!(3), json!(77)));
        let (_, again) = call(&h.state, "POST", "/watch/measurement", Some(body.to_string())).await;
        assert_eq!(again, json!({"stored": 0, "duplicate": true}));
        let r = lake_rows(&h, "watch_raw");
        assert_eq!(some(&column(&r, "sender")), ["aa:bb:cc:00:00:01", "aa:bb:cc:00:00:02", "aa:bb:cc:00:00:03"].map(String::from).to_vec());
        assert_eq!(some(&column(&r, "channel")), ["6", "36", "9"].map(String::from).to_vec());
        assert_eq!((some(&column(&r, "rssi")), some(&column(&r, "batch_id")), some(&column(&r, "device"))), (vec!["-61".to_string(), "-70".into(), "-80".into()], vec!["77".to_string(); 3], vec!["w".to_string(); 3]));
        assert_eq!(column(&r, "ts")[0].as_deref(), Some("1761580800000000"));
        assert_eq!(column(&r, "device_ts")[0].as_deref(), Some("5000"));
        assert_eq!([2412u16, 2472, 2484, 5180, 5955, 1000].map(channel_of), [Some(1), Some(13), Some(14), Some(36), Some(1), None]);
    }

    #[tokio::test]
    async fn watch_app_example_payload_is_accepted_verbatim() {
        let h = harness(false);
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../contract/measurement_example.json")).unwrap();
        let kotlin = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../wear/app/src/test/resources/measurement_example.json")).unwrap();
        assert_eq!(text, kotlin);
        let (status, resp) = call(&h.state, "POST", "/watch/measurement", Some(text.clone())).await;
        assert_eq!((status, resp["stored"].clone(), resp["batch_id"].clone()), (StatusCode::OK, json!(7), json!(1761580800500123i64)));
        let (_, again) = call(&h.state, "POST", "/watch/measurement", Some(text)).await;
        assert_eq!(again["stored"], json!(0));
        assert_eq!(again["duplicate"], json!(true));
        let r = lake_rows(&h, "watch_raw");
        let mut kinds = some(&column(&r, "sensor_type"));
        kinds.sort();
        assert_eq!(kinds, ["battery", "charging", "hr", "motion", "offbody", "rssi", "temp"].map(String::from).to_vec());
        assert_eq!(some(&column(&r, "device")), vec!["pixel-watch".to_string(); 7]);
        assert!(some(&column(&r, "sender")).contains(&"aa:bb:cc:00:00:01".to_string()));
    }

    #[tokio::test]
    async fn legacy_endpoints_write_new_tables_and_keep_contract() {
        let h = harness(true);
        let (status, body) = call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"stored": 4, "room": "wohnzimmer"})));
        call(&h.state, "POST", "/api/scan", Some(scan_body())).await;
        let raw = lake_rows(&h, "watch_raw");
        assert_eq!(column(&raw, "sender").len(), 4);
        assert!(column(&raw, "channel").iter().all(|c| c.is_some()));
        let model = lake_rows(&h, "labels");
        assert_eq!((some(&column(&model, "source")), some(&column(&model, "room"))), (vec!["watch".to_string(), "model".to_string()], vec!["wohnzimmer".to_string(); 2]));
        assert!(column(&model, "confidence")[1].as_ref().unwrap().parse::<f64>().unwrap() > 0.9);
        assert_eq!(column(&model, "model_id")[1].as_deref(), Some("room_model.onnx"));
        assert!(column(&model, "probs")[1].as_ref().unwrap().contains("wohnzimmer"));
        let (_, batch) = call(&h.state, "POST", "/api/scans", Some(fixture("batch_example.json"))).await;
        assert_eq!(batch["stored"], 4);
        assert_eq!(column(&lake_rows(&h, "watch_raw"), "sender").len(), 8);
        let (status, labelled) = call(&h.state, "POST", "/api/label", label_body("pixel-watch", 1_000, 2_000, "bad")).await;
        assert_eq!((status, labelled), (StatusCode::OK, json!({"labelled": 0})));
        let (status, labelled) = call(&h.state, "POST", "/watch/label", Some(json!({"device": "pixel-watch", "from": 3_000, "to": 4_000, "room": "flur"}).to_string())).await;
        assert_eq!((status, labelled), (StatusCode::OK, json!({"labelled": 0})));
        let l = lake_rows(&h, "labels");
        let watch: Vec<usize> = (0..column(&l, "source").len()).filter(|&i| column(&l, "source")[i].as_deref() == Some("watch")).collect();
        assert_eq!(watch.len(), 3);
        assert_eq!((column(&l, "room")[watch[2]].as_deref(), column(&l, "from_ts")[watch[2]].as_deref(), column(&l, "to_ts")[watch[2]].as_deref()), (Some("flur"), Some("3000000"), Some("4000000")));
        assert_eq!(call(&h.state, "POST", "/watch/label", label_body("pixel-watch", 0, 10, "Bad")).await.0, StatusCode::BAD_REQUEST);
    }

    fn matcher_harness(model_dir: &str) -> Harness {
        let head = format!("away_guard_minutes = 0\n[watchmatch]\nenabled = true\nmodel_dir = '{}'\nscan_fresh_s = 600\n", model_dir.replace('\\', "/"));
        harness_with(false, &head, "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n[[rooms]]\nname = 'schlafzimmer'\nnodes = [6]\n")
    }

    fn fixture_models() -> String {
        format!("{FIXTURES}/watchroom")
    }

    fn long_body(batch: u64, ts: i64, rssi: [i64; 3]) -> Value {
        let mut samples: Vec<Value> = rssi
            .iter()
            .enumerate()
            .map(|(i, r)| json!({"elapsed_ns": 1_000 + i as i64, "ts": ts, "sensor_type": "rssi", "sensor_name": "wifi", "value": r, "unit": "dBm", "sender": format!("AA:BB:CC:00:00:0{}", i + 1), "freq": 2437}))
            .collect();
        samples.push(json!({"elapsed_ns": 2_000, "ts": ts, "sensor_type": "hr", "sensor_name": "hr", "value": 64.0, "unit": "bpm"}));
        samples.push(json!({"elapsed_ns": 3_000, "ts": ts, "sensor_type": "battery", "value": 80}));
        samples.push(json!({"elapsed_ns": 4_000, "ts": ts, "sensor_type": "temp", "value": 33.4, "unit": "C"}));
        json!({"device": "pixel-watch", "batch_id": batch, "sent_ts": ts, "clock_offset_ms": -120, "app_version": "1.4", "samples": samples})
    }

    #[tokio::test]
    async fn scan_reply_carries_matcher_guess_with_top_rooms() {
        let h = matcher_harness(&fixture_models());
        let body = json!({"device": "pixel-watch", "ts": now_ms(), "aps": [{"bssid": "aa:bb:cc:00:00:01", "rssi": -40, "freq": 2437}, {"bssid": "aa:bb:cc:00:00:02", "rssi": -60, "freq": 2437}, {"bssid": "aa:bb:cc:00:00:03", "rssi": -90, "freq": 2437}]});
        let (status, resp) = call(&h.state, "POST", "/api/scan", Some(body.to_string())).await;
        let m = &resp["match"];
        assert_eq!((status, m["room"].clone(), m["abstained"].clone(), m["reason"].clone(), m["model"].clone()), (StatusCode::OK, json!("wohnzimmer"), json!(false), Value::Null, json!("v1")));
        assert!(m["p"].as_f64().unwrap() > 0.9 && m["top"].as_array().unwrap().len() == 3 && m["top"][0]["room"] == "wohnzimmer");
    }

    #[tokio::test]
    async fn scan_reply_without_model_abstains_with_no_model() {
        let dir = std::env::temp_dir().join(format!("heatd-empty-models-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let h = matcher_harness(dir.to_str().unwrap());
        let body = json!({"device": "pixel-watch", "ts": now_ms(), "aps": [{"bssid": "aa:bb:cc:00:00:01", "rssi": -40, "freq": 2437}]});
        let (_, resp) = call(&h.state, "POST", "/api/scan", Some(body.to_string())).await;
        assert_eq!(resp["match"], json!({"room": null, "p": 0.0, "abstained": true, "reason": "no_model", "top": [], "model": null}));
        let (_, batch) = call(&h.state, "POST", "/api/scans", Some(json!({"scans": [{"device": "pixel-watch", "ts": now_ms() + 1_000, "aps": body["aps"].clone()}]}).to_string())).await;
        assert_eq!(batch["match"]["reason"], "no_model");
    }

    #[tokio::test]
    async fn long_format_is_stored_idempotently_and_feeds_the_matcher() {
        let h = matcher_harness(&fixture_models());
        let now = now_ms();
        let body = long_body(7, now, [-40, -60, -90]).to_string();
        let (status, resp) = call(&h.state, "POST", "/watch/measurement", Some(body.clone())).await;
        assert_eq!((status, resp["stored"].clone(), resp["batch_id"].clone(), resp["match"]["room"].clone(), resp["match"]["abstained"].clone()), (StatusCode::OK, json!(6), json!(7), json!("wohnzimmer"), json!(false)));
        let (_, again) = call(&h.state, "POST", "/watch/measurement", Some(body)).await;
        assert_eq!(again, json!({"stored": 0, "duplicate": true, "batch_id": 7}));
        let raw = lake_rows(&h, "watch_raw");
        assert_eq!(some(&column(&raw, "sensor_type")), ["rssi", "rssi", "rssi", "hr", "battery", "temp"].map(String::from).to_vec());
        assert_eq!(some(&column(&raw, "sender"))[..4], ["aa:bb:cc:00:00:01", "aa:bb:cc:00:00:02", "aa:bb:cc:00:00:03", ""].map(String::from));
        assert_eq!(some(&column(&raw, "rssi"))[..4], ["-40", "-60", "-90", "0"].map(String::from));
        assert_eq!((column(&raw, "value")[3].as_deref(), column(&raw, "clock_offset_ms")[0].as_deref(), column(&raw, "elapsed_ns")[1].as_deref(), column(&raw, "channel")[0].as_deref(), column(&raw, "unit")[0].as_deref()), (Some("64.0"), Some("-120"), Some("1001"), Some("6"), Some("dBm")));
        let inference = lake_rows(&h, "watch_inference");
        assert_eq!((some(&column(&inference, "result_room")), some(&column(&inference, "matcher")), some(&column(&inference, "state"))), (vec!["wohnzimmer".to_string()], vec!["room".to_string()], vec!["rest".to_string()]));
        let presence = crate::rules::current_presence(&h.state, now_ms()).unwrap().unwrap();
        assert_eq!(presence.room.as_deref(), Some("wohnzimmer"));
        assert_eq!(presence.occupancy(&h.state.config), crate::rules::Occupancy::Room("wohnzimmer"));
        let (_, health) = call(&h.state, "GET", "/health", None).await;
        assert_eq!((health["watch"]["model_version"].clone(), health["watch"]["abstain"][0]["total"].clone(), health["watch"]["samples"]["hr"].clone(), health["watch"]["samples"]["rssi"].clone()), (json!("v1"), json!(1), json!(1), json!(3)));
        let (_, metrics) = call_text(&h.state, "/metrics").await;
        assert!(metrics.contains("heatd_watch_inference_total{matcher=\"room\",state=\"rest\"} 1") && metrics.contains("heatd_watch_samples_total{sensor_type=\"hr\"} 1"), "{metrics}");
        let (status, _) = call(&h.state, "POST", "/watch/measurement", Some(long_body(8, now + 1000, [-75, -45, -60]).to_string())).await;
        assert_eq!(status, StatusCode::OK);
        let moved = crate::rules::current_presence(&h.state, now_ms()).unwrap().unwrap();
        assert_eq!(moved.room.as_deref(), Some("schlafzimmer"));
    }

    async fn call_text(state: &AppState, uri: &str) -> (StatusCode, String) {
        let request = Request::builder().method("GET").uri(uri).body(Body::empty()).unwrap();
        let response = router(state.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        (status, String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap())
    }

    #[tokio::test]
    async fn long_format_rejects_bad_samples_and_accepts_string_batch_ids() {
        let h = matcher_harness(&fixture_models());
        let now = now_ms();
        let mut bad = long_body(1, now, [-40, -60, -90]);
        bad["samples"][3]["sensor_type"] = json!("magnetometer");
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(bad.to_string())).await.0, StatusCode::BAD_REQUEST);
        let mut nosender = long_body(1, now, [-40, -60, -90]);
        nosender["samples"][0].as_object_mut().unwrap().remove("sender");
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(nosender.to_string())).await.0, StatusCode::BAD_REQUEST);
        let mut missing = long_body(1, now, [-40, -60, -90]);
        missing["samples"][0].as_object_mut().unwrap().remove("value");
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(missing.to_string())).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        let mut named = long_body(1, now, [-40, -60, -90]);
        named["batch_id"] = json!("pixel-watch-000123");
        let (status, first) = call(&h.state, "POST", "/watch/measurement", Some(named.to_string())).await;
        assert_eq!((status, first["stored"].clone()), (StatusCode::OK, json!(6)));
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(named.to_string())).await.1["duplicate"], json!(true));
        assert_eq!(lake_rows(&h, "watch_raw").iter().map(|b| b.num_rows()).sum::<usize>(), 6);
        assert!(h.state.storage.seen_id("pixel-watch", "batch:pixel-watch-000123").unwrap());
        let mut negative = long_body(1, now, [-40, -60, -90]);
        negative["batch_id"] = json!(-4);
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(negative.to_string())).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn watch_sensors_are_stored() {
        let h = harness(false);
        let body = json!({"app_version": "1.4", "sensors": [
            {"name": "com.google.sensor.skin_temperature", "type": 65555, "vendor": "Google", "resolution": 0.01, "maxRange": 60.0},
            {"sensor_name": "Heart Rate", "android_type": 21}]});
        let (status, resp) = call(&h.state, "POST", "/watch/sensors", Some(body.to_string())).await;
        assert_eq!((status, resp), (StatusCode::OK, json!({"stored": 2})));
        let rows = lake_rows(&h, "watch_sensors");
        assert_eq!((some(&column(&rows, "sensor_name")), some(&column(&rows, "android_type")), some(&column(&rows, "app_version"))), (vec!["com.google.sensor.skin_temperature".to_string(), "Heart Rate".into()], vec!["65555".to_string(), "21".into()], vec!["1.4".to_string(); 2]));
        assert_eq!((column(&rows, "vendor")[1].clone(), column(&rows, "max_range")[0].as_deref()), (None, Some("60.0")));
        assert_eq!(call(&h.state, "POST", "/watch/sensors", Some(json!({"sensors": []}).to_string())).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn missing_model_abstains_and_presence_falls_back() {
        let empty = tempfile::tempdir().unwrap();
        let h = matcher_harness(empty.path().to_str().unwrap());
        let now = now_ms();
        let (status, _) = call(&h.state, "POST", "/watch/measurement", Some(long_body(1, now, [-40, -60, -90]).to_string())).await;
        assert_eq!(status, StatusCode::OK);
        let inference = lake_rows(&h, "watch_inference");
        assert_eq!((some(&column(&inference, "reason")), some(&column(&inference, "abstained")), some(&column(&inference, "model_version"))), (vec!["no_model".to_string()], vec!["true".to_string()], vec!["none".to_string()]));
        assert!(!h.state.watchmatch.active());
        assert!(crate::rules::current_presence(&h.state, now_ms()).unwrap().is_none());
        call(&h.state, "POST", "/api/scan", Some(scan_at(now + 1000, json!({})))).await;
        let legacy = crate::rules::current_presence(&h.state, now_ms()).unwrap().unwrap();
        assert_eq!((legacy.room.as_deref(), legacy.source), (Some("wohnzimmer"), "stay_label"));
        let (_, health) = call(&h.state, "GET", "/health", None).await;
        assert_eq!(health["watch"]["abstain"][0]["abstained"], json!(2));
    }

    fn stay_harness() -> Harness {
        harness_with(false, "away_guard_minutes = 0
sleep_room = 'schlafzimmer'
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
[[rooms]]
name = 'schlafzimmer'
nodes = [6]
[[rooms]]
name = 'flur'
")
    }

    fn wanted(h: &Harness, now: i64) -> Vec<(String, f64, &'static str, &'static str, bool)> {
        let noon = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let presence = crate::rules::current_presence(&h.state, now).unwrap();
        crate::rules::desired(noon, &h.state.config, presence.as_ref(), &presence.as_ref().and_then(|p| p.detected(&h.state.config)).into_iter().collect(), &Default::default(), &Default::default(), None).into_iter().map(|d| (d.room, d.setpoint, d.reason, d.source, d.sleep)).collect()
    }

    #[tokio::test]
    async fn stay_label_without_model_occupies_the_room_until_it_expires_or_the_wearer_moves() {
        let h = stay_harness();
        let now = now_ms();
        let post = |extra: Value| {
            let mut v = json!({"device": "pixel-watch"});
            extra.as_object().unwrap().iter().for_each(|(k, x)| v[k] = x.clone());
            call(&h.state, "POST", "/api/scan", Some(v.to_string()))
        };
        post(json!({"ts": now - 60_000, "label": "wohnzimmer", "motion": "still", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]})).await;
        assert_eq!(wanted(&h, now), vec![("wohnzimmer".to_string(), 21.0, "occupied", "stay_label", false), ("schlafzimmer".to_string(), 18.0, "default", "stay_label", false)]);
        assert_eq!(wanted(&h, now + 46 * 60_000)[0].1, 18.0);
        post(json!({"ts": now - 20_000, "motion": "moving"})).await;
        assert_eq!(wanted(&h, now)[0].1, 18.0);
    }

    #[tokio::test]
    async fn label_endpoint_sets_the_stay_and_an_unlabeled_scan_ends_it() {
        let h = stay_harness();
        let now = now_ms();
        call(&h.state, "POST", "/api/label", label_body("pixel-watch", now - 120_000, now - 1_000, "wohnzimmer")).await;
        assert_eq!(wanted(&h, now)[0].2, "occupied");
        let unlabeled = |ts: i64, extra: Value| {
            let mut v = json!({"ts": ts, "device": "pixel-watch", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]});
            extra.as_object().unwrap().iter().for_each(|(k, x)| v[k] = x.clone());
            Some(v.to_string())
        };
        call(&h.state, "POST", "/api/scan", unlabeled(now, json!({}))).await;
        call(&h.state, "POST", "/api/scan", unlabeled(now + 20_000, json!({}))).await;
        assert_eq!(wanted(&h, now)[0].2, "occupied");
        call(&h.state, "POST", "/api/scan", unlabeled(now + 60_000, json!({"heat": false}))).await;
        assert_eq!(wanted(&h, now)[0].2, "occupied");
        call(&h.state, "POST", "/api/scan", unlabeled(now + 60_000, json!({}))).await;
        assert_eq!(wanted(&h, now)[0].2, "default");
    }

    #[tokio::test]
    async fn label_progress_dedupes_against_the_last_counted_tap_not_a_sliding_chain() {
        let now = now_ms();
        let iso = chrono::DateTime::from_timestamp_millis(now - 3_600_000).unwrap().to_rfc3339();
        let base = now - 1_800_000;
        let cfg = format!("[[rooms]]
name = 'bad'
nodes = [7]
[watchmatch]
labels_since = '{iso}'
");
        for (offsets, expected) in [(vec![0, 40_000, 80_000], 3), (vec![0, 20_000], 1)] {
            let h = harness_with(false, "away_guard_minutes = 0
", &cfg);
            for at in offsets {
                call(&h.state, "POST", "/watch/label", label_body("pixel-watch", base + at - 1_000, base + at + 1_000, "bad")).await;
            }
            assert_eq!(call(&h.state, "GET", "/api/labels/progress", None).await.1["rooms"], json!([{"room": "bad", "n": expected, "heatable": true}]));
        }
    }

    #[tokio::test]
    async fn bedtime_flag_keeps_the_bedroom_at_its_night_value_and_is_stored() {
        let h = stay_harness();
        let now = now_ms();
        call(&h.state, "POST", "/api/scan", Some(json!({"ts": now, "device": "pixel-watch", "label": "schlafzimmer", "bedtime": true, "motion": "still", "aps": [{"bssid": "aa:bb:cc:dd:ee:ff", "rssi": -50, "freq": 2412}]}).to_string())).await;
        assert_eq!(h.state.storage.device_statuses().unwrap()[0].bedtime, Some(true));
        assert_eq!(wanted(&h, now)[1], ("schlafzimmer".to_string(), 18.0, "sleep", "stay_label", true));
        let mut long = long_body(900, now + 1000, [-40, -60, -90]);
        long["bedtime"] = json!(false);
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(long.to_string())).await.0, StatusCode::OK);
        assert_eq!(h.state.storage.device_statuses().unwrap()[0].bedtime, Some(false));
    }

    #[tokio::test]
    async fn burst_delivered_scans_are_replayed_in_order_and_set_a_hold() {
        let head = format!("away_guard_minutes = 0\n[watchmatch]\nenabled = true\nmodel_dir = '{}'\n", fixture_models().replace('\\', "/"));
        let h = harness_with(false, &head, "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n[[rooms]]\nname = 'schlafzimmer'\nnodes = [6]\n");
        let now = now_ms();
        let ap = |b: &str, r: i32| json!({"bssid": b, "rssi": r, "freq": 2437});
        let living = [ap("aa:bb:cc:00:00:01", -45), ap("aa:bb:cc:00:00:02", -67), ap("aa:bb:cc:00:00:03", -82)];
        let scans: Vec<Value> = [4i64, 30, 17, 10].iter().map(|m| json!({"device": "pixel-watch", "ts": now - m * 60_000, "aps": living.clone(), "queued": true})).collect();
        let (status, body) = call(&h.state, "POST", "/api/scans", Some(json!({"scans": scans}).to_string())).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["match"]["room"], json!("wohnzimmer"));
        let rows = lake_rows(&h, "watch_inference");
        assert_eq!(rows.iter().map(|b| b.num_rows()).sum::<usize>(), 4);
        let ts: Vec<i64> = column(&rows, "ts").into_iter().flatten().map(|t| t.parse().unwrap()).collect();
        assert!(ts.windows(2).all(|w| w[0] <= w[1]));
        assert!(some(&column(&rows, "result_room")).contains(&"wohnzimmer".to_string()));
        let hold = h.state.watchmatch.effective(now).unwrap().unwrap();
        assert_eq!((hold.0.as_str(), hold.1), ("wohnzimmer", now - 4 * 60_000));
    }

    #[tokio::test]
    async fn legacy_scan_and_phase_one_body_feed_the_matcher_too() {
        let h = matcher_harness(&fixture_models());
        let now = now_ms();
        let phase_one = json!({"device": "w", "ts": now, "id": "m-9", "measurements": [
            {"sender": "aa:bb:cc:00:00:01", "rssi": -75}, {"sender": "aa:bb:cc:00:00:02", "rssi": -45}, {"sender": "aa:bb:cc:00:00:03", "rssi": -60}]});
        call(&h.state, "POST", "/watch/measurement", Some(phase_one.to_string())).await;
        let raw = lake_rows(&h, "watch_raw");
        assert_eq!((some(&column(&raw, "sensor_type")), column(&raw, "value")[0].as_deref()), (vec!["rssi".to_string(); 3], Some("-75.0")));
        assert_eq!(h.state.watchmatch.effective(now_ms()).unwrap().unwrap().0, "schlafzimmer");
        call(&h.state, "POST", "/api/scan", Some(scan_at(now + 2000, json!({"device": "pixel-watch"})))).await;
        assert_eq!(lake_rows(&h, "watch_inference").iter().map(|b| b.num_rows()).sum::<usize>(), 2);
    }

    fn scan_form(batch: u64, ts: i64, id: &str, away: bool, motion: &str) -> Value {
        let aps = [("aa:bb:cc:00:00:01", -45, 2412), ("aa:bb:cc:00:00:02", -67, 5180), ("aa:bb:cc:00:00:03", -82, 2437), ("aa:bb:cc:00:00:99", -90, 2462)];
        let samples: Vec<Value> = aps.iter().map(|(b, r, f)| json!({"elapsed_ns": 900_000_000_000i64, "ts": ts, "sensor_type": "rssi", "sensor_name": "wifi", "value": *r as f64, "unit": "dBm", "sender": b, "freq": f})).collect();
        json!({"device": "pixel-watch", "batch_id": batch, "sent_ts": ts + 5, "clock_offset_ms": 100, "app_version": "2.5", "samples": samples, "id": id, "motion": motion, "power": "normal", "away": away, "label": "kueche", "queued": true})
    }

    #[tokio::test]
    async fn rssi_batch_in_scan_form_runs_the_full_phase_one_path() {
        let head = format!("away_guard_minutes = 0\n[watchmatch]\nenabled = true\nmodel_dir = '{}'\nscan_fresh_s = 600\n", fixture_models().replace('\\', "/"));
        let h = harness_with(true, &head, "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n");
        let now = now_ms();
        let body = scan_form(500, now, "pixel-watch-000001", false, "still");
        let (status, resp) = call(&h.state, "POST", "/watch/measurement", Some(body.to_string())).await;
        assert_eq!((status, resp["stored"].clone(), resp["batch_id"].clone(), resp["room"].clone()), (StatusCode::OK, json!(4), json!(500), json!("wohnzimmer")));
        assert!(resp["probability"].as_f64().unwrap() > 0.9);
        assert_eq!(resp["rooms"][0]["room"], json!("wohnzimmer"));
        assert!(resp["aps"].as_array().is_some_and(|a| !a.is_empty()));
        assert_eq!((h.state.storage.count("scans").unwrap(), h.state.storage.count("device_state").unwrap(), h.state.storage.count("predictions").unwrap()), (4, 1, 1));
        let st = &h.state.storage.device_statuses().unwrap()[0];
        assert_eq!((st.motion, st.power, st.away), (Some(Motion::Still), Some(Power::Normal), false));
        assert_eq!(h.state.storage.scan_labels("pixel-watch").unwrap().iter().filter(|(_, l)| l.as_deref() == Some("kueche")).count(), 1);
        let raw = lake_rows(&h, "watch_raw");
        assert_eq!(some(&column(&raw, "sensor_type")), vec!["rssi".to_string(); 4]);
        let labels = lake_rows(&h, "labels");
        assert_eq!(some(&column(&labels, "source")), ["watch", "model"].map(String::from).to_vec());
        assert_eq!(some(&column(&lake_rows(&h, "watch_inference"), "result_room")), vec!["wohnzimmer".to_string()]);
        let (_, again) = call(&h.state, "POST", "/watch/measurement", Some(body.to_string())).await;
        assert_eq!(again, json!({"stored": 0, "duplicate": true, "batch_id": 500}));
        assert_eq!(h.state.storage.count("device_state").unwrap(), 1);
        let schedule = "[[rooms.schedules]]
days = ['weekdays']
from = '06:00'
to = '08:30'
setpoint = 21.0
";
        let g = harness_with(false, "away_guard_minutes = 0
", &format!("[[rooms]]
name = 'a'
nodes = [5]
{schedule}"));
        let monday_7 = NaiveDate::from_ymd_opt(2025, 10, 27).unwrap().and_hms_opt(7, 0, 0).unwrap();
        for (batch, ts, id, away, motion) in [(502, now - 40 * 60_000, "pixel-watch-000002", true, "moving"), (503, now - 5 * 60_000, "pixel-watch-000003", true, "still")] {
            assert_eq!(call(&g.state, "POST", "/watch/measurement", Some(scan_form(batch, ts, id, away, motion).to_string())).await.0, StatusCode::OK);
        }
        let away = control_step(&g.state, monday_7, now).await.unwrap();
        assert!(away.iter().all(|w| (w.setpoint, w.reason) == (18.0, "away")));
        call(&g.state, "POST", "/watch/measurement", Some(scan_form(504, now + 1, "pixel-watch-000004", false, "moving").to_string())).await;
        let kinds = some(&column(&lake_rows(&g, "events"), "kind"));
        assert_eq!((kinds.iter().filter(|k| *k == "presence_leave").count(), kinds.iter().filter(|k| *k == "presence_arrive").count()), (1, 1));
    }

    #[tokio::test]
    async fn watch_offbody_value_one_means_on_the_wrist() {
        let h = matcher_harness(&fixture_models());
        let now = now_ms();
        let mut worn = long_body(1, now, [-40, -60, -90]);
        worn["samples"].as_array_mut().unwrap().push(json!({"elapsed_ns": 5_000, "ts": now - 1000, "sensor_type": "offbody", "sensor_name": "low_latency_offbody", "value": 1.0, "unit": "bool"}));
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(worn.to_string())).await.0, StatusCode::OK);
        let mut off = long_body(2, now + 120_000, [-40, -60, -90]);
        off["samples"].as_array_mut().unwrap().push(json!({"elapsed_ns": 6_000, "ts": now + 60_000, "sensor_type": "offbody", "sensor_name": "low_latency_offbody", "value": 0.0, "unit": "bool"}));
        assert_eq!(call(&h.state, "POST", "/watch/measurement", Some(off.to_string())).await.0, StatusCode::OK);
        call(&h.state, "POST", "/watch/measurement", Some(long_body(3, now + 180_000, [-40, -60, -90]).to_string())).await;
        let inference = lake_rows(&h, "watch_inference");
        assert_eq!(some(&column(&inference, "state")), ["rest", "offbody", "offbody"].map(String::from).to_vec());
        assert_eq!(some(&column(&inference, "result_room"))[0], "wohnzimmer");
        assert_eq!(some(&column(&inference, "reason"))[1], "unknown_state");
    }

    #[tokio::test]
    async fn ambient_readings_are_validated_and_stored() {
        let h = harness(false);
        let now = now_ms();
        let body = |source: &str, ts: i64, readings: Value| json!({"source": source, "ts": ts, "readings": readings}).to_string();
        let good = json!([{"sensor": "nvme_c", "value": 41.5, "unit": "C"}, {"sensor": "pkg_w", "value": 3.25, "unit": "W"}]);
        let (status, reply) = call(&h.state, "POST", "/api/ambient", Some(body("minix", now, good.clone()))).await;
        assert_eq!((status, reply["stored"].clone()), (StatusCode::OK, json!(2)));
        let rows = lake_rows(&h, "ambient");
        assert_eq!(some(&column(&rows, "sensor")), vec!["nvme_c", "pkg_w"]);
        assert_eq!(some(&column(&rows, "source")), vec!["minix", "minix"]);
        assert_eq!(some(&column(&rows, "value")), vec!["41.5", "3.25"]);
        assert_eq!(some(&column(&rows, "unit")), vec!["C", "W"]);
        assert_eq!(some(&column(&rows, "ts"))[0], (now * 1000).to_string());
        let bad_reading = |r: Value| body("minix", now, json!([r]));
        let bad = [
            body("pc", now, good.clone()),
            body("minix", now, json!([])),
            body("minix", now + 2 * 86_400_000, good.clone()),
            body("minix", now - 31 * 86_400_000, good.clone()),
            bad_reading(json!({"sensor": "Nvme C", "value": 1.0, "unit": "C"})),
            bad_reading(json!({"sensor": "nvme_c", "value": 1.0, "unit": ""})),
            body("minix", now, json!(vec![json!({"sensor": "a", "value": 1.0, "unit": "C"}); 33])),
            "{\"source\":\"minix\"}".to_string(),
        ];
        for b in bad {
            assert!(call(&h.state, "POST", "/api/ambient", Some(b.clone())).await.0.is_client_error(), "{b}");
        }
        assert_eq!(lake_rows(&h, "ambient").iter().map(|b| b.num_rows()).sum::<usize>(), 2);
    }

    #[tokio::test]
    async fn usage_endpoint_validates_the_range_and_returns_the_structure() {
        let h = harness(false);
        assert_eq!(call(&h.state, "GET", "/api/usage?from=2026-10-20&to=2026-10-19", None).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&h.state, "GET", "/api/usage?from=x&to=2026-10-19", None).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&h.state, "GET", "/api/usage?from=2026-01-01&to=2026-10-19", None).await.0, StatusCode::BAD_REQUEST);
        let (status, body) = call(&h.state, "GET", "/api/usage?from=2026-10-19&to=2026-10-20", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((body["from"].clone(), body["days"].clone()), (json!("2026-10-19"), json!([])));
        assert_eq!(body["totals"]["house"]["valve_hours"], json!(0.0));
    }

    fn raise_prompt(h: &Harness, question: &'static str) {
        let cfg = h.state.config.window.clone();
        h.state.windows.lock().unwrap().test_prompt(&cfg, "wohnzimmer", question, now_ms());
    }

    #[tokio::test]
    async fn window_prompt_rides_scan_replies_only_while_a_watch_is_home() {
        let h = harness_with(false, "away_guard_minutes = 0\n[watchmatch]\nanchor_devices = ['minix-anchor']\n", "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n");
        let now = now_ms();
        assert!(call(&h.state, "POST", "/api/scan", Some(scan_at(now, json!({})))).await.1.get("window_prompt").is_none());
        raise_prompt(&h, "open");
        let (_, body) = call(&h.state, "POST", "/api/scan", Some(scan_at(now + 1_000, json!({})))).await;
        assert_eq!((body["window_prompt"]["room"].as_str(), body["window_prompt"]["question"].as_str()), (Some("wohnzimmer"), Some("open")));
        assert!(body["window_prompt"]["id"].as_str().is_some_and(|id| !id.is_empty()));
        for hidden in [json!({"away": true}), json!({"queued": true}), json!({"device": "minix-anchor"})] {
            let (_, body) = call(&h.state, "POST", "/api/scan", Some(scan_at(now + 2_000, hidden))).await;
            assert!(body.get("window_prompt").is_none(), "{body}");
        }
        let batch = json!({"scans": [serde_json::from_str::<Value>(&scan_at(now + 3_000, json!({}))).unwrap()]}).to_string();
        let (_, body) = call(&h.state, "POST", "/api/scans", Some(batch)).await;
        assert_eq!(body["window_prompt"]["question"], "open");
    }

    #[tokio::test]
    async fn window_label_answers_a_prompt_without_touching_the_window_state() {
        let h = harness(false);
        raise_prompt(&h, "closed");
        let id = h.state.windows.lock().unwrap().prompt(&h.state.config.window, now_ms()).unwrap()["id"].as_str().unwrap().to_string();
        let answer = json!({"device": "pixel-watch", "ts": now_ms(), "room": "wohnzimmer", "open": true, "prompt_id": id, "label_id": "l1"}).to_string();
        let (status, body) = call(&h.state, "POST", "/watch/window_label", Some(answer.clone())).await;
        assert_eq!((status, body["stored"].clone(), body["manual"].clone()), (StatusCode::OK, json!(1), json!(false)));
        assert!(h.state.windows.lock().unwrap().open_rooms().is_empty());
        assert_eq!(call(&h.state, "POST", "/watch/window_label", Some(answer)).await.1, json!({"stored": 0, "duplicate": true}));
        let labels = lake_rows(&h, "labels");
        let (_, scan) = call(&h.state, "POST", "/api/scan", Some(scan_at(now_ms(), json!({})))).await;
        assert!(scan.get("window_prompt").is_none(), "answered prompt is gone");
        assert_eq!(some(&column(&labels, "source")), ["window"]);
        assert_eq!((some(&column(&labels, "window_open")), some(&column(&labels, "room")), some(&column(&labels, "heat")), some(&column(&labels, "label_id"))), (vec!["true".to_string()], vec!["wohnzimmer".to_string()], vec!["false".to_string()], vec!["l1".to_string()]));
    }

    #[tokio::test]
    async fn manual_window_label_drives_the_window_state_and_void_reverts_it() {
        let h = harness(false);
        let manual = |open: bool, id: &str| Some(json!({"device": "pixel-watch", "ts": now_ms(), "room": "wohnzimmer", "open": open, "prompt_id": null, "label_id": id}).to_string());
        let (status, body) = call(&h.state, "POST", "/watch/window_label", manual(true, "m1")).await;
        assert_eq!((status, body["manual"].clone(), body["window_open"].clone()), (StatusCode::OK, json!(true), json!(["wohnzimmer"])));
        let noon = chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let frost = control_step(&h.state, noon, 1_000).await.unwrap();
        assert_eq!(frost[0].reason, "window_open");
        assert_eq!(call(&h.state, "POST", "/watch/window_label", manual(false, "m2")).await.1["window_open"], json!([]));
        call(&h.state, "POST", "/watch/window_label", manual(true, "m3")).await;
        assert_eq!(h.state.windows.lock().unwrap().open_rooms().len(), 1);
        let (status, _) = call(&h.state, "POST", "/watch/label/void", Some(json!({"device": "pixel-watch", "label_id": "m3"}).to_string())).await;
        assert_eq!(status, StatusCode::OK);
        assert!(h.state.windows.lock().unwrap().open_rooms().is_empty());
        assert_eq!(some(&column(&lake_rows(&h, "labels"), "source")), ["window", "window", "window", "void"]);
    }

    fn answer_body(answer: Option<&str>, open: Option<bool>, prompt: &str, label: &str, via: Option<&str>) -> Option<String> {
        Some(json!({"device": "pixel-watch", "ts": now_ms(), "room": "wohnzimmer", "open": open, "answer": answer, "via": via, "prompt_id": prompt, "label_id": label}).to_string())
    }

    fn prompt_id(h: &Harness) -> String {
        h.state.windows.lock().unwrap().prompt(&h.state.config.window, now_ms()).unwrap()["id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn window_answers_yes_and_no_drive_confirmation_and_unknown_timeout_never_do() {
        let h = harness(false);
        let mut seen = Vec::new();
        for (answer, via) in [("yes", "notification"), ("no", "page"), ("unknown", "swipe"), ("timeout", "expiry")] {
            raise_prompt(&h, "closed");
            let id = prompt_id(&h);
            let (status, body) = call(&h.state, "POST", "/watch/window_label", answer_body(Some(answer), None, &id, &format!("a-{answer}"), Some(via))).await;
            assert_eq!((status, body["stored"].clone(), body["answer"].clone()), (StatusCode::OK, json!(1), json!(answer)));
            assert!(h.state.windows.lock().unwrap().prompt(&h.state.config.window, now_ms()).is_none(), "{answer} clears the prompt");
            h.state.windows.lock().unwrap().test_forget_prompt_gap();
            seen.push(h.state.windows.lock().unwrap().test_label_count());
        }
        assert_eq!(seen, [1, 2, 2, 2]);
        let labels = lake_rows(&h, "labels");
        assert_eq!(some(&column(&labels, "answer")), ["yes", "no", "unknown", "timeout"]);
        assert_eq!(some(&column(&labels, "via")), ["notification", "page", "swipe", "expiry"]);
        assert_eq!(some(&column(&labels, "window_open")), ["true", "false", "-", "-"]);
    }

    #[tokio::test]
    async fn window_answer_unknown_leaves_an_open_window_and_rejects_bad_values() {
        let h = harness(false);
        call(&h.state, "POST", "/watch/window_label", Some(json!({"device": "pixel-watch", "ts": now_ms(), "room": "wohnzimmer", "open": true, "label_id": "m1"}).to_string())).await;
        raise_prompt(&h, "closed");
        let id = prompt_id(&h);
        let (_, body) = call(&h.state, "POST", "/watch/window_label", answer_body(Some("unknown"), None, &id, "u1", None)).await;
        assert_eq!(body["window_open"], json!(["wohnzimmer"]));
        for bad in [answer_body(Some("maybe"), None, &id, "b1", None), answer_body(None, None, &id, "b2", None)] {
            let status = call(&h.state, "POST", "/watch/window_label", bad).await.0;
            assert!(status.is_client_error(), "{status}");
        }
        assert_eq!(call(&h.state, "POST", "/watch/window_label", answer_body(Some("yes"), Some(false), &id, "b3", None)).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&h.state, "POST", "/watch/window_label", answer_body(Some("no"), None, &id, "b4", Some("telepathy"))).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&h.state, "POST", "/watch/window_label", Some(json!({"device": "w", "ts": 1, "room": "wohnzimmer", "answer": "voided"}).to_string())).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(call(&h.state, "POST", "/watch/window_label", answer_body(Some("unknown"), Some(true), &id, "b5", None)).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn window_answer_voided_voids_the_earlier_answer_of_the_prompt() {
        let h = harness(false);
        raise_prompt(&h, "closed");
        let id = prompt_id(&h);
        call(&h.state, "POST", "/watch/window_label", answer_body(Some("yes"), None, &id, "first", Some("notification"))).await;
        assert_eq!(h.state.windows.lock().unwrap().test_label_count(), 1);
        let (status, body) = call(&h.state, "POST", "/watch/window_label", answer_body(Some("voided"), None, &id, "second", Some("undo"))).await;
        assert_eq!((status, body["answer"].clone()), (StatusCode::OK, json!("voided")));
        assert_eq!(h.state.windows.lock().unwrap().test_label_count(), 0);
        let labels = lake_rows(&h, "labels");
        assert_eq!(some(&column(&labels, "source")), ["window", "window", "void", "void"]);
        assert_eq!(some(&column(&labels, "answer"))[..2], ["yes", "voided"]);
        assert_eq!(some(&column(&labels, "window_open"))[..2], ["true", "-"]);
        let mut voided: Vec<_> = column(&labels, "voided_label_id").into_iter().flatten().collect();
        voided.sort();
        assert_eq!(voided, ["first", "second"]);
    }

    #[tokio::test]
    async fn old_client_window_label_without_answer_keeps_the_old_behaviour() {
        let h = harness(false);
        raise_prompt(&h, "closed");
        let id = prompt_id(&h);
        let old = json!({"device": "pixel-watch", "ts": now_ms(), "room": "wohnzimmer", "open": false, "prompt_id": id, "label_id": "old"}).to_string();
        let (status, body) = call(&h.state, "POST", "/watch/window_label", Some(old)).await;
        assert_eq!((status, body["stored"].clone(), body["answer"].clone()), (StatusCode::OK, json!(1), json!("no")));
        let labels = lake_rows(&h, "labels");
        assert_eq!((some(&column(&labels, "window_open")), some(&column(&labels, "answer")), some(&column(&labels, "via"))), (vec!["false".to_string()], vec!["no".to_string()], vec!["-".to_string()]));
        assert_eq!(h.state.windows.lock().unwrap().test_label_count(), 1);
    }

    #[tokio::test]
    async fn late_manual_window_label_is_stored_without_changing_the_window_state() {
        let h = harness(false);
        let late = json!({"device": "pixel-watch", "ts": now_ms() - 400_000, "room": "wohnzimmer", "open": true, "prompt_id": null, "label_id": "late"}).to_string();
        let (status, body) = call(&h.state, "POST", "/watch/window_label", Some(late)).await;
        assert_eq!((status, body["stored"].clone(), body["window_open"].clone()), (StatusCode::OK, json!(1), json!([])));
        assert_eq!(lake_rows(&h, "labels").len(), 1);
    }

    #[tokio::test]
    async fn window_label_rejects_unknown_rooms_and_empty_devices() {
        let h = harness(false);
        for body in [json!({"device": "pixel-watch", "ts": 1, "room": "keller", "open": true}), json!({"device": "", "ts": 1, "room": "wohnzimmer", "open": true}), json!({"device": "w", "ts": 1, "room": "wohnzimmer", "open": true, "label_id": ""})] {
            assert_eq!(call(&h.state, "POST", "/watch/window_label", Some(body.to_string())).await.0, StatusCode::BAD_REQUEST);
        }
        assert_eq!(call(&h.state, "POST", "/watch/window_label", Some(json!({"device": "w", "ts": 1}).to_string())).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(lake_rows(&h, "labels").is_empty());
    }

    fn late_harness() -> Harness {
        let head = format!("away_guard_minutes = 0\n[watchmatch]\nenabled = true\nmodel_dir = '{}'\nscan_fresh_s = 36000\n", fixture_models().replace('\\', "/"));
        harness_with(false, &head, "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n")
    }

    fn restarted(h: &Harness) -> AppState {
        h.state.sink.flush().unwrap();
        AppState { watchmatch: WatchMatch::new(&h.state.config.watchmatch, h.state.sink.clone(), h.state.status.clone()), tracker: Default::default(), commanded: Default::default(), ..h.state.clone() }
    }

    #[tokio::test]
    async fn restart_restores_room_and_occupancy_inside_the_timeout() {
        let h = late_harness();
        let now = now_ms();
        call(&h.state, "POST", "/watch/measurement", Some(scan_form(700, now - 5 * 60_000, "pixel-watch-000700", false, "still").to_string())).await;
        let fresh = restarted(&h);
        assert!(fresh.watchmatch.effective(now).is_none_or(|m| m.is_none()) && fresh.watchmatch.stay().is_none());
        let summary = crate::restore::restore(&fresh, now).unwrap();
        assert!(summary.starts_with("room wohnzimmer"), "{summary}");
        let held = fresh.watchmatch.effective(now).unwrap().unwrap();
        assert_eq!((held.0.as_str(), fresh.watchmatch.stay().map(|s| s.1)), ("wohnzimmer", Some("kueche".to_string())));
        let p = crate::rules::current_presence(&fresh, now).unwrap().unwrap();
        assert_eq!((p.detected(&fresh.config), p.prediction_age_minutes.unwrap().round()), (Some("wohnzimmer".into()), 5.0));
        let step = fresh.commanded.lock().unwrap().occ_probe(Some("wohnzimmer"), now, 0);
        assert!(step.held.contains("wohnzimmer"));
        assert!(fresh.storage.last_predictions().unwrap().is_empty());
        assert_eq!(fresh.watchmatch.holds()[0].1, "wohnzimmer");
    }

    #[tokio::test]
    async fn restart_keeps_the_recent_window_block() {
        let h = late_harness();
        let now = now_ms();
        for (kind, minutes_ago) in [(kind::WINDOW_OPEN, 100), (kind::WINDOW_CLOSE, 90)] {
            let mut e = lake::Event::now(kind, "heatd").with_detail(json!({"room": "wohnzimmer"}));
            e.ts = (now - minutes_ago * 60_000) * 1000;
            h.state.sink.append(e).unwrap();
        }
        let old = lake::Event { ts: (now - 1000 * 60_000) * 1000, ..lake::Event::now(kind::WINDOW_CLOSE, "heatd").with_detail(json!({"room": "kueche"})) };
        h.state.sink.append(old).unwrap();
        let fresh = AppState { windows: Default::default(), ..restarted(&h) };
        assert_eq!(fresh.windows.lock().unwrap().open_ago_min("wohnzimmer", now), None);
        assert_eq!(crate::restore::restore_windows(&fresh, now).unwrap(), 2);
        let ago = fresh.windows.lock().unwrap().open_ago_min("wohnzimmer", now).unwrap();
        assert!((ago - 90.0).abs() < 0.01, "{ago}");
        assert_eq!(fresh.windows.lock().unwrap().open_ago_min("kueche", now), None);
    }

    #[tokio::test]
    async fn restart_rebuilds_an_open_window_without_a_close_and_refuses_the_morning_boost() {
        for (source, minutes_ago) in [("manual", 195), ("auto", 195), ("manual", 800)] {
            let h = late_harness();
            let now = now_ms();
            let mut e = lake::Event::now(kind::WINDOW_OPEN, "heatd").with_detail(json!({"room": "wohnzimmer", "source": source}));
            e.ts = (now - minutes_ago * 60_000) * 1000;
            h.state.sink.append(e).unwrap();
            let fresh = AppState { windows: Default::default(), boost: crate::boost::Boost::new(&h.state.config), ..restarted(&h) };
            assert_eq!(crate::restore::restore_windows(&fresh, now).unwrap(), 1);
            let still_open = fresh.windows.lock().unwrap().open_rooms().contains("wohnzimmer");
            assert_eq!(still_open, source == "manual" && minutes_ago < 720, "{source} {minutes_ago}");
            fresh.boost.set_model(crate::boostlearn::tests::light_model());
            let step = |ago_ms: i64, sleep: bool| {
                let t = now - ago_ms;
                for (attribute, value) in [(crate::window::LOCAL_TEMPERATURE, 16.0), (crate::window::PI_HEATING_DEMAND, 10.0)] {
                    fresh.boost.observe(5, attribute, value, t);
                }
                let window_ago_min = fresh.windows.lock().unwrap().open_ago_min("wohnzimmer", t);
                let rooms = [crate::boost::RoomIn { room: "wohnzimmer".into(), setpoint: if sleep { 18.0 } else { 21.0 }, blocked: None, no_raise: false, no_supply: false, window_ago_min }];
                fresh.boost.step(&crate::boost::StepIn { now_ms: t, hour: 6.5, outdoor: Some((5.0, None)), radiation: None, presence_known: true, sleep, away: false, rooms: &rooms });
            };
            step(60_000, true);
            step(0, false);
            let view = fresh.boost.view("wohnzimmer");
            let reason = view["reason"].as_str().unwrap();
            assert!(reason.starts_with("kein Boost: Fenster war vor"), "{source} {minutes_ago} {reason}");
        }
    }

    #[tokio::test]
    async fn restart_orders_stays_by_label_end_and_honours_late_voids() {
        let h = late_harness();
        let now = now_ms();
        let label = |id: &str, from: i64, to: i64| json!({"device": "pixel-watch", "from": from, "to": to, "label": "kueche", "label_id": id}).to_string();
        call(&h.state, "POST", "/watch/label", Some(label("stale", now - 3 * 3_600_000, now - 2 * 3_600_000))).await;
        let fresh = restarted(&h);
        crate::restore::restore(&fresh, now_ms()).unwrap();
        assert!(fresh.watchmatch.stay().is_none());
        call(&h.state, "POST", "/watch/label", Some(label("gone", now - 600_000, now - 300_000))).await;
        call(&h.state, "POST", "/watch/label", Some(label("kept", now - 900_000, now - 800_000))).await;
        call(&h.state, "POST", "/watch/label", Some(label("foreign", now - 700_000, now - 500_000))).await;
        call(&h.state, "POST", "/watch/label/void", Some(json!({"device": "pixel-watch", "label_id": "gone", "ts": now - 400_000}).to_string())).await;
        call(&h.state, "POST", "/watch/label/void", Some(json!({"device": "other-watch", "label_id": "foreign", "ts": now - 300_000}).to_string())).await;
        let fresh = restarted(&h);
        crate::restore::restore(&fresh, now_ms()).unwrap();
        let stay = fresh.watchmatch.stay().unwrap();
        assert_eq!(stay.2, now - 500_000);
        assert!(fresh.watchmatch.void_stay("pixel-watch", "foreign"));
    }

    #[tokio::test]
    async fn restart_ignores_data_older_than_the_timeout() {
        let h = late_harness();
        let now = now_ms();
        call(&h.state, "POST", "/watch/measurement", Some(scan_form(701, now - 90 * 60_000, "pixel-watch-000701", false, "still").to_string())).await;
        let fresh = restarted(&h);
        let summary = crate::restore::restore(&fresh, now).unwrap();
        assert!(summary.starts_with("room -"), "{summary}");
        assert!(fresh.watchmatch.effective(now).is_none_or(|m| m.is_none()) && fresh.watchmatch.stay().is_none());
    }

    #[tokio::test]
    async fn restart_while_away_stays_away_and_respects_the_guard() {
        let h = late_harness();
        let now = now_ms();
        for (batch, ts, id, motion) in [(702, now - 40 * 60_000, "pixel-watch-000702", "moving"), (703, now - 5 * 60_000, "pixel-watch-000703", "still")] {
            call(&h.state, "POST", "/watch/measurement", Some(scan_form(batch, ts, id, true, motion).to_string())).await;
        }
        let fresh = restarted(&h);
        assert!(!fresh.tracker.lock().unwrap().confirmed("pixel-watch"));
        let summary = crate::restore::restore(&fresh, now).unwrap();
        assert!(summary.contains("away true"), "{summary}");
        assert!(fresh.tracker.lock().unwrap().confirmed("pixel-watch"));
        let p = crate::rules::current_presence(&fresh, now).unwrap().unwrap();
        assert_eq!(p.occupancy(&fresh.config), crate::rules::Occupancy::Away);
        let guarded = harness_with(false, "away_guard_minutes = 60
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        call(&guarded.state, "POST", "/watch/measurement", Some(scan_form(704, now - 40 * 60_000, "pixel-watch-000704", true, "moving").to_string())).await;
        let again = restarted(&guarded);
        crate::restore::restore(&again, now).unwrap();
        assert!(!again.tracker.lock().unwrap().confirmed("pixel-watch"));
    }

    #[tokio::test]
    async fn restart_mid_away_seeds_the_boost_with_the_true_away_start() {
        for (home_after_min, boosted) in [(10, false), (30, true)] {
            let h = late_harness();
            let now = now_ms();
            for (batch, ts, id, motion) in [(702, now - 40 * 60_000, "pixel-watch-000702", "moving"), (703, now - 5 * 60_000, "pixel-watch-000703", "still")] {
                call(&h.state, "POST", "/watch/measurement", Some(scan_form(batch, ts, id, true, motion).to_string())).await;
            }
            let fresh = AppState { boost: crate::boost::Boost::new(&h.state.config), ..restarted(&h) };
            crate::restore::restore(&fresh, now).unwrap();
            fresh.boost.set_model(crate::boostlearn::tests::light_model());
            let step = |after_min: i64, away: bool, setpoint: f64| {
                let t = now + after_min * 60_000;
                for (attribute, value) in [(crate::window::LOCAL_TEMPERATURE, 15.0), (crate::window::PI_HEATING_DEMAND, 10.0)] {
                    fresh.boost.observe(5, attribute, value, t);
                }
                let rooms = [crate::boost::RoomIn { room: "wohnzimmer".into(), setpoint, blocked: None, no_raise: false, no_supply: false, window_ago_min: None }];
                fresh.boost.step(&crate::boost::StepIn { now_ms: t, hour: 17.5, outdoor: Some((5.0, None)), radiation: None, presence_known: true, sleep: false, away, rooms: &rooms });
            };
            step(0, true, 18.0);
            step(home_after_min, false, 21.0);
            let view = fresh.boost.view("wohnzimmer");
            assert_eq!(view["state"] == "armed", boosted, "{view}");
            if !boosted {
                assert_eq!(view["reason"], "kein Boost: nur 50 min weg (< 60)");
            }
        }
    }

    #[tokio::test]
    async fn boost_api_refuses_without_a_bundle_and_reports_the_state() {
        let h = harness(false);
        let (status, body) = call(&h.state, "POST", "/api/boost", Some(json!({"room": "wohnzimmer", "minutes": 5}).to_string())).await;
        assert_eq!((status, body["ok"].clone(), body["reason"].as_str()), (StatusCode::CONFLICT, false.into(), Some("kein Boost-Modell geladen")));
        let (status, body) = call(&h.state, "POST", "/api/boost", Some(json!({"room": "keller"}).to_string())).await;
        assert_eq!((status, body["reason"].as_str()), (StatusCode::NOT_FOUND, Some("unbekannter Raum keller")));
        let (status, body) = call(&h.state, "GET", "/api/boost", None).await;
        assert_eq!((status, body["rooms"][0]["room"].as_str(), body["rooms"][0]["boost"]["state"].as_str(), body["rooms"][0]["boost"]["reason"].as_str(), body["summary"]["model_version"].is_null()), (StatusCode::OK, Some("wohnzimmer"), Some("idle"), Some("kein Boost-Modell geladen"), true));
        let (_, state) = call(&h.state, "GET", "/api/state", None).await;
        assert_eq!((state["rooms"][0]["boost"]["reason"].as_str(), state["boost"]["enabled"].as_bool()), (Some("kein Boost-Modell geladen"), Some(true)));
        assert!(call_text(&h.state, "/metrics").await.1.contains("heatd_boost_model_loaded 0"));
    }

    #[tokio::test]
    async fn boost_api_decides_through_the_model_and_the_window_route_uses_the_intent_layer() {
        let h = harness(false);
        h.state.boost.set_model(crate::boostlearn::tests::light_model());
        let now = now_ms();
        for (attribute, value) in [(crate::window::LOCAL_TEMPERATURE, 16.0), (crate::window::PI_HEATING_DEMAND, 10.0)] {
            h.state.boost.observe(5, attribute, value, now);
        }
        let rooms = [crate::boost::RoomIn { room: "wohnzimmer".into(), setpoint: 20.0, blocked: None, no_raise: false, no_supply: false, window_ago_min: None }];
        h.state.boost.step(&crate::boost::StepIn { now_ms: now, hour: 6.5, outdoor: Some((5.0, None)), radiation: None, presence_known: true, sleep: false, away: false, rooms: &rooms });
        let (status, body) = call(&h.state, "POST", "/api/boost", Some(json!({"room": "wohnzimmer", "minutes": 3.0}).to_string())).await;
        assert_eq!((status, body["ok"].clone(), body["state"].as_str(), body["cycle"]["minutes"].as_f64(), body["source"].as_str()), (StatusCode::OK, true.into(), Some("armed"), Some(3.0), Some("manual")));
        assert_eq!(body["scenario"], "manual");
        let (status, body) = call(&h.state, "POST", "/api/boost", Some(json!({"room": "wohnzimmer"}).to_string())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(body["reason"].as_str().unwrap().contains("laeuft bereits"), "{body}");
        let (status, body) = call(&h.state, "POST", "/api/window", Some(json!({"room": "wohnzimmer", "open": true}).to_string())).await;
        assert_eq!((status, body["window_open"].clone()), (StatusCode::OK, json!(["wohnzimmer"])));
        let (_, body) = call(&h.state, "POST", "/api/window", Some(json!({"room": "wohnzimmer", "open": false}).to_string())).await;
        assert_eq!(body["window_open"], json!([]));
    }

    #[tokio::test]
    async fn phone_block_metric_and_presence_reason() {
        let h = harness_with(false, "[presence.phone]
mac = 'aa:bb:cc:dd:ee:ff'
subnet = '192.0.2.0/24'
", "[[rooms]]
name = 'wohnzimmer'
nodes = [5]
");
        let (_, before) = call(&h.state, "GET", "/api/state", None).await;
        assert_eq!((before["phone"]["present"].clone(), before["presence"].clone()), (json!(false), Value::Null));
        assert!(call_text(&h.state, "/metrics").await.1.contains("heatd_phone_present 0"));
        h.state.tracker.lock().unwrap().phone_probe(now_ms(), Some(42), 1_200_000);
        let (_, after) = call(&h.state, "GET", "/api/state", None).await;
        assert_eq!((after["phone"]["present"].clone(), after["phone"]["ip_last_octet"].clone(), after["phone"]["why"].clone()), (json!(true), json!(42), json!("Handy im WLAN")));
        assert_eq!((after["presence"]["occupancy"].clone(), after["presence"]["source"].clone(), after["presence"]["why"].clone()), (json!("unknown"), json!("phone_wifi"), json!("Handy im WLAN")));
        assert!(call_text(&h.state, "/metrics").await.1.contains("heatd_phone_present 1"));
        let off = harness(false);
        let (_, state) = call(&off.state, "GET", "/api/state", None).await;
        assert!(state["phone"].is_null() && !call_text(&off.state, "/metrics").await.1.contains("heatd_phone_present"));
    }

    const ADMIN_TOKEN: &str = "adm1n-9f3a7c1e5b2d4a6c8e0f1a3b5c7d9e2f";
    const WATCH_TOKEN: &str = "w4tch-71c3e5a9b2d4f6081a3c5e7b9d2f4a60";

    struct Secured {
        h: Harness,
        guard: Guard,
        _tokens: tempfile::TempDir,
    }

    fn secured(admin_mode: &str, watch_mode: &str, http_extra: &str, auth_extra: &str) -> Secured {
        let tokens = tempfile::tempdir().unwrap();
        std::fs::write(tokens.path().join("admin"), format!("{ADMIN_TOKEN}\n")).unwrap();
        std::fs::write(tokens.path().join("watch"), WATCH_TOKEN).unwrap();
        let base = tokens.path().to_str().unwrap().replace('\\', "/");
        let head = format!("away_guard_minutes = 0\n[http]\n{http_extra}\n[http.auth]\nadmin_token_file = '{base}/admin'\nwatch_token_file = '{base}/watch'\nadmin_mode = '{admin_mode}'\nwatch_mode = '{watch_mode}'\n{auth_extra}\n");
        let h = harness_with(false, &head, "[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n");
        let guard = Guard::load(&h.state.config.http).unwrap();
        Secured { h, guard, _tokens: tokens }
    }

    impl Secured {
        async fn via(&self, peer: &str, method: &str, uri: &str, bearer: Option<&str>, body: Option<String>) -> (StatusCode, Value, axum::http::HeaderMap) {
            let mut builder = Request::builder().method(method).uri(uri).header("content-type", "application/json").header("origin", "http://evil.example");
            if let Some(token) = bearer {
                builder = builder.header("authorization", format!("Bearer {token}"));
            }
            let mut request = builder.body(body.map_or_else(Body::empty, Body::from)).unwrap();
            request.extensions_mut().insert(ConnectInfo(format!("{peer}:50000").parse::<SocketAddr>().unwrap()));
            let response = router_with(self.h.state.clone(), self.guard.clone()).oneshot(request).await.unwrap();
            let (status, headers) = (response.status(), response.headers().clone());
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), headers)
        }

        async fn code(&self, method: &str, uri: &str, bearer: Option<&str>) -> StatusCode {
            self.via("192.168.1.10", method, uri, bearer, None).await.0
        }
    }

    const ADMIN_URI: &str = "/api/usage?from=x&to=y";
    const WATCH_URI: &str = "/api/state";

    #[test]
    fn subnets_match_v4_v6_and_mapped_addresses() {
        let trusted = |ip: &str| DEFAULT_TRUSTED.iter().any(|n| Net::parse(n).unwrap().contains(ip.parse().unwrap()));
        for ip in ["127.0.0.1", "::1", "10.1.2.3", "172.16.0.1", "172.31.255.254", "192.168.7.8", "169.254.1.1", "fd12::1", "fe80::1", "::ffff:192.168.1.5"] {
            assert!(trusted(ip), "{ip}");
        }
        for ip in ["8.8.8.8", "172.32.0.1", "100.64.0.1", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!trusted(ip), "{ip}");
        }
        assert!(Net::parse("192.0.2.0/24").unwrap().contains("192.0.2.200".parse().unwrap()));
        assert!(!Net::parse("192.0.2.0/24").unwrap().contains("192.0.3.1".parse().unwrap()));
        assert!(Net::parse("0.0.0.0/0").unwrap().contains("8.8.8.8".parse().unwrap()));
        assert!(Net::parse("203.0.113.7").unwrap().contains("203.0.113.7".parse().unwrap()));
        assert!(Net::parse("10.0.0.0/33").is_err() && Net::parse("nope").is_err() && Net::parse("::/129").is_err());
    }

    #[test]
    fn constant_time_compare_agrees_with_equality() {
        assert!(ct_eq(b"abc", b"abc") && ct_eq(b"", b""));
        assert!(!ct_eq(b"abc", b"abd") && !ct_eq(b"abc", b"ab") && !ct_eq(b"abc", b"abcd") && !ct_eq(b"\0bc", b"abc"));
    }

    #[test]
    fn startup_refuses_missing_short_and_placeholder_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, text: &str| {
            std::fs::write(dir.path().join(name), text).unwrap();
            dir.path().join(name).to_str().unwrap().replace('\\', "/")
        };
        let load = |admin: String| {
            let toml = format!("[http.auth]\nadmin_token_file = '{admin}'\nadmin_mode = 'enforce'\n");
            Guard::load(&Config::parse(&toml).unwrap().http).map(|_| ()).map_err(|e| format!("{e:#}"))
        };
        assert!(load(file("good", ADMIN_TOKEN)).is_ok());
        assert!(load(dir.path().join("absent").to_str().unwrap().replace('\\', "/")).unwrap_err().contains("admin token file"));
        assert!(load(file("short", "abc123def456")).unwrap_err().contains("at least 32"));
        assert!(load(file("blank", "   \n")).unwrap_err().contains("at least 32"));
        assert!(load(file("spaced", &format!("{ADMIN_TOKEN} {ADMIN_TOKEN}"))).unwrap_err().contains("without whitespace"));
        for placeholder in ["change-me-change-me-change-me-change-me", "CHANGEME0123456789abcdef0123456789", "placeholder-token-0123456789abcdef", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"] {
            assert!(load(file("ph", placeholder)).unwrap_err().contains("placeholder"), "{placeholder}");
        }
        let same = file("same", ADMIN_TOKEN);
        let toml = format!("[http.auth]\nadmin_token_file = '{same}'\nadmin_mode = 'enforce'\nwatch_token_file = '{same}'\nwatch_mode = 'log'\n");
        assert!(Guard::load(&Config::parse(&toml).unwrap().http).err().unwrap().to_string().contains("must differ"));
    }

    #[test]
    fn config_refuses_active_mode_without_token_file_and_bad_limits() {
        assert!(Config::parse("[http.auth]\nadmin_mode = 'enforce'\n").unwrap_err().to_string().contains("admin_token_file is empty"));
        assert!(Config::parse("[http.auth]\nwatch_mode = 'log'\n").unwrap_err().to_string().contains("watch_token_file is empty"));
        assert!(Config::parse("[http.auth]\nadmin_mode = 'sometimes'\n").is_err());
        assert!(Config::parse("[http]\ntrusted_subnets = ['300.1.1.1/8']\n").is_err());
        assert!(Config::parse("[http]\nmax_body_bytes = 0\n").is_err());
        let default = Config::parse("").unwrap().http;
        assert_eq!((default.auth.admin_mode, default.auth.watch_mode, default.trusted_subnets.len()), (AuthMode::Off, AuthMode::Off, DEFAULT_TRUSTED.len()));
    }

    #[tokio::test]
    async fn off_mode_without_auth_section_changes_nothing() {
        let h = harness(false);
        assert_eq!(call(&h.state, "GET", WATCH_URI, None).await.0, StatusCode::OK);
        assert_eq!(call(&h.state, "GET", ADMIN_URI, None).await.0, StatusCode::BAD_REQUEST);
        let s = Secured { guard: Guard::unchecked(&h.state.config.http), h, _tokens: tempfile::tempdir().unwrap() };
        assert_eq!(s.via("8.8.8.8", "GET", WATCH_URI, None, None).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn production_guard_on_default_section_checks_sources() {
        let h = harness(false);
        let s = Secured { guard: Guard::load(&h.state.config.http).unwrap(), h, _tokens: tempfile::tempdir().unwrap() };
        assert_eq!(s.via("8.8.8.8", "GET", WATCH_URI, None, None).await.0, StatusCode::FORBIDDEN);
        assert_eq!(s.via("192.168.1.10", "GET", WATCH_URI, None, None).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn loopback_stays_trusted_with_custom_subnets() {
        let http = HttpSection { trusted_subnets: vec!["100.64.0.0/10".into()], ..Default::default() };
        let g = Guard::load(&http).unwrap();
        assert!(g.trusted(Some("127.0.0.1".parse().unwrap())) && g.trusted(Some("::1".parse().unwrap())) && g.trusted(Some("100.64.1.1".parse().unwrap())));
        assert!(!g.trusted(Some("192.168.1.10".parse().unwrap())));
        let http = HttpSection { auth: crate::config::AuthSection { watch_mode: AuthMode::Log, watch_token_file: "x".into(), ..http.auth.clone() }, ..http };
        assert!(Guard::load(&http).err().unwrap().to_string().contains("admin_mode is off"));
    }

    #[tokio::test]
    async fn enforce_requires_the_matching_role() {
        let s = secured("enforce", "enforce", "", "");
        for uri in [ADMIN_URI, WATCH_URI] {
            assert_eq!(s.code("GET", uri, None).await, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(s.code("GET", uri, Some("nope")).await, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(s.code("GET", uri, Some(&ADMIN_TOKEN.to_uppercase())).await, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(s.code("GET", uri, Some(&ADMIN_TOKEN[..ADMIN_TOKEN.len() - 1])).await, StatusCode::UNAUTHORIZED, "{uri}");
        }
        assert_eq!(s.code("GET", ADMIN_URI, Some(ADMIN_TOKEN)).await, StatusCode::BAD_REQUEST);
        assert_eq!(s.code("GET", WATCH_URI, Some(ADMIN_TOKEN)).await, StatusCode::OK);
        assert_eq!(s.code("GET", WATCH_URI, Some(WATCH_TOKEN)).await, StatusCode::OK);
        let (status, body, _) = s.via("192.168.1.10", "GET", ADMIN_URI, Some(WATCH_TOKEN), None).await;
        assert_eq!((status, body["error"].as_str().map(|e| e.starts_with("Verboten"))), (StatusCode::FORBIDDEN, Some(true)));
        let (status, body, headers) = s.via("192.168.1.10", "GET", ADMIN_URI, None, None).await;
        assert_eq!((status, body["error"].as_str().map(|e| e.starts_with("Nicht autorisiert")), headers.get("www-authenticate").map(|v| v.as_bytes())), (StatusCode::UNAUTHORIZED, Some(true), Some(&b"Bearer"[..])));
        let lower = Request::builder().uri(WATCH_URI).header("authorization", format!("bearer {WATCH_TOKEN}")).body(Body::empty()).unwrap();
        let mut lower = lower;
        lower.extensions_mut().insert(ConnectInfo("192.168.1.10:1".parse::<SocketAddr>().unwrap()));
        assert_eq!(router_with(s.h.state.clone(), s.guard.clone()).oneshot(lower).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn every_watch_endpoint_accepts_the_watch_token_and_everything_else_needs_admin() {
        let s = secured("enforce", "enforce", "", "");
        let watch = [("POST", "/api/scan"), ("POST", "/api/scans"), ("GET", "/api/state"), ("GET", "/api/boost"), ("POST", "/api/boost"), ("GET", "/api/experiment"), ("POST", "/api/experiment"), ("GET", "/api/setpoint"), ("POST", "/api/setpoint"), ("DELETE", "/api/setpoint"), ("POST", "/api/label"), ("POST", "/api/label/void"), ("GET", "/api/labels/progress"), ("POST", "/watch/measurement"), ("POST", "/watch/sensors"), ("POST", "/watch/label"), ("POST", "/watch/window_label"), ("POST", "/watch/label/void"), ("GET", "/watch/update"), ("GET", "/watch/update.apk")];
        for (method, uri) in watch {
            assert_ne!(s.code(method, uri, Some(WATCH_TOKEN)).await, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_ne!(s.code(method, uri, Some(WATCH_TOKEN)).await, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
        for (method, uri) in [("POST", "/api/snapshot"), ("POST", "/api/window"), ("POST", "/api/window_label"), ("POST", "/api/ambient"), ("GET", "/api/usage"), ("GET", "/nonexistent")] {
            assert_eq!(s.code(method, uri, Some(WATCH_TOKEN)).await, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_ne!(s.code(method, uri, Some(ADMIN_TOKEN)).await, StatusCode::FORBIDDEN, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn log_mode_accepts_counts_and_reports_in_metrics() {
        let s = secured("enforce", "log", "", "");
        assert_eq!(s.code("GET", WATCH_URI, None).await, StatusCode::OK);
        assert_eq!(s.code("GET", WATCH_URI, Some("bad")).await, StatusCode::OK);
        assert_eq!(s.code("GET", WATCH_URI, Some(WATCH_TOKEN)).await, StatusCode::OK);
        assert_eq!(s.code("GET", ADMIN_URI, None).await, StatusCode::UNAUTHORIZED);
        let request = Request::builder().uri("/metrics").body(Body::empty()).unwrap();
        let mut request = request;
        request.extensions_mut().insert(ConnectInfo("192.168.1.10:1".parse::<SocketAddr>().unwrap()));
        let response = router_with(s.h.state.clone(), s.guard.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let text = String::from_utf8(response.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        for line in [
            "heatd_http_auth_failures_total{scope=\"watch\",mode=\"log\",result=\"missing\"} 1",
            "heatd_http_auth_failures_total{scope=\"watch\",mode=\"log\",result=\"invalid\"} 1",
            "heatd_http_auth_failures_total{scope=\"admin\",mode=\"enforce\",result=\"missing\"} 1",
            "heatd_http_auth_enforcing{role=\"admin\"} 1",
            "heatd_http_auth_enforcing{role=\"watch\"} 0",
            "heatd_http_source_rejected_total 0",
        ] {
            assert!(text.contains(line), "{line}\n{text}");
        }
    }

    #[tokio::test]
    async fn plan_and_assistant_routes_accept_the_watch_token_and_refuse_anonymous_calls() {
        let s = secured("enforce", "enforce", "", "");
        assert_eq!(s.code("DELETE", "/api/plans/x", None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(s.code("DELETE", "/api/plans/x", Some(WATCH_TOKEN)).await, StatusCode::NOT_FOUND);
        assert_eq!(s.code("GET", "/api/plans", Some(WATCH_TOKEN)).await, StatusCode::OK);
        assert_eq!(s.code("POST", "/api/assistant", None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(s.code("POST", "/api/assistant/confirm", Some(WATCH_TOKEN)).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn health_stays_open_and_metrics_can_require_admin() {
        let open = secured("enforce", "enforce", "", "");
        assert_eq!(open.code("GET", "/health", None).await, StatusCode::OK);
        assert_eq!(open.code("GET", "/metrics", None).await, StatusCode::OK);
        let closed = secured("enforce", "enforce", "", "metrics_require_admin = true");
        assert_eq!(closed.code("GET", "/health", None).await, StatusCode::OK);
        assert_eq!(closed.code("GET", "/metrics", None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(closed.code("GET", "/metrics", Some(WATCH_TOKEN)).await, StatusCode::FORBIDDEN);
        assert_eq!(closed.code("GET", "/metrics", Some(ADMIN_TOKEN)).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn source_check_runs_before_auth_and_rejects_public_addresses() {
        let s = secured("enforce", "enforce", "", "");
        for peer in ["127.0.0.1", "10.9.8.7", "192.168.1.20", "172.20.1.1"] {
            assert_eq!(s.via(peer, "GET", WATCH_URI, Some(WATCH_TOKEN), None).await.0, StatusCode::OK, "{peer}");
        }
        for peer in ["8.8.8.8", "203.0.113.9", "100.64.0.5"] {
            let (status, body, _) = s.via(peer, "GET", WATCH_URI, Some(WATCH_TOKEN), None).await;
            assert_eq!((status, body["error"].as_str().map(|e| e.contains("Quelladresse"))), (StatusCode::FORBIDDEN, Some(true)), "{peer}");
            assert_eq!(s.via(peer, "GET", "/health", None, None).await.0, StatusCode::FORBIDDEN, "{peer}");
        }
        let (status, ..) = s.via("203.0.113.9", "GET", WATCH_URI, None, None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let missing = Request::builder().uri("/health").body(Body::empty()).unwrap();
        assert_eq!(router_with(s.h.state.clone(), s.guard.clone()).oneshot(missing).await.unwrap().status(), StatusCode::FORBIDDEN);
        let custom = secured("enforce", "enforce", "trusted_subnets = ['203.0.113.0/24']", "");
        assert_eq!(custom.via("203.0.113.9", "GET", WATCH_URI, Some(WATCH_TOKEN), None).await.0, StatusCode::OK);
        assert_eq!(custom.via("192.168.1.2", "GET", WATCH_URI, Some(WATCH_TOKEN), None).await.0, StatusCode::FORBIDDEN);
        let rejected = s.guard.metrics();
        assert!(rejected.contains("heatd_http_source_rejected_total 8"), "{rejected}");
    }

    #[tokio::test]
    async fn oversized_bodies_are_rejected_and_no_cors_headers_are_sent() {
        let s = secured("off", "off", "max_body_bytes = 64", "");
        let small = json!({"device": "w", "from": 2, "to": 1, "label": "a"}).to_string();
        assert_eq!(s.via("192.168.1.10", "POST", "/api/label", None, Some(small)).await.0, StatusCode::BAD_REQUEST);
        let big = json!({"device": "w", "from": 2, "to": 1, "label": "a".repeat(500)}).to_string();
        let (status, _, headers) = s.via("192.168.1.10", "POST", "/api/label", None, Some(big.clone())).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(headers.keys().all(|k| !k.as_str().starts_with("access-control")));
        let mut request = Request::builder().method("POST").uri("/api/label").header("content-type", "application/json").body(Body::from(big)).unwrap();
        request.headers_mut().remove("content-length");
        request.extensions_mut().insert(ConnectInfo("192.168.1.10:1".parse::<SocketAddr>().unwrap()));
        let response = router_with(s.h.state.clone(), s.guard.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let options = s.via("192.168.1.10", "OPTIONS", "/api/label", None, None).await;
        assert!(options.2.keys().all(|k| !k.as_str().starts_with("access-control")));
    }

    #[test]
    fn example_configs_ship_placeholder_token_paths_and_the_safe_rollout_modes() {
        for file in ["heatd.example.toml", "deploy/docker/heatd.docker.toml"] {
            let text = std::fs::read_to_string(format!("{}/../../{file}", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let http = Config::parse(&text).unwrap().http;
            assert_eq!((http.auth.admin_mode, http.auth.watch_mode, http.auth.metrics_require_admin), (AuthMode::Enforce, AuthMode::Log, false), "{file}");
            assert!(http.auth.admin_token_file.ends_with("heatd_admin_token") && http.auth.watch_token_file.ends_with("heatd_watch_token"), "{file}");
        }
    }
}
