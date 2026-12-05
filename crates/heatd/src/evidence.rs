use crate::config::Config;
use crate::http::AppState;
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const ZERO: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const SHA256_OID: [u8; 9] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const ALERT_POLL: Duration = Duration::from_secs(30);
const TSA_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EvidenceSection {
    pub enabled: bool,
    pub interval_min: u64,
    pub tsa: Vec<String>,
    pub dir: String,
}

impl Default for EvidenceSection {
    fn default() -> Self {
        Self { enabled: true, interval_min: 60, tsa: vec!["https://freetsa.org/tsr".into(), "http://timestamp.digicert.com".into()], dir: String::new() }
    }
}

impl EvidenceSection {
    pub fn dir_in(&self, data_dir: &str) -> PathBuf {
        if self.dir.is_empty() { Path::new(data_dir).join("evidence") } else { PathBuf::from(&self.dir) }
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        bail!("bad hex");
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|e| anyhow!(e))).collect()
}

pub fn sha_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn escape(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_canonical(value: &Value, out: &mut String) -> Result<()> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) if n.is_i64() || n.is_u64() => out.push_str(&n.to_string()),
        Value::Number(_) => bail!("floats are not allowed in evidence entries"),
        Value::String(s) => escape(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            out.push('{');
            for (i, (key, item)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                escape(key, out);
                out.push(':');
                write_canonical(item, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

pub fn canonical(value: &Value) -> Result<String> {
    let mut out = String::new();
    write_canonical(value, &mut out)?;
    Ok(out)
}

pub fn entry_hash(entry: &Value) -> Result<String> {
    let mut body = entry.as_object().ok_or_else(|| anyhow!("entry is not an object"))?.clone();
    body.remove("hash");
    Ok(sha_hex(canonical(&Value::Object(body))?.as_bytes()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    pub seq: u64,
    pub hash: String,
}

pub struct Chain {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Chain {
    pub fn new(path: PathBuf) -> Self {
        Self { path, lock: Mutex::new(()) }
    }

    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    pub fn entries(&self) -> Result<Vec<Value>> {
        let Ok(text) = std::fs::read_to_string(&self.path) else { return Ok(Vec::new()) };
        let torn = !text.ends_with('\n') && !text.is_empty();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        let mut out = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            match serde_json::from_str(l) {
                Ok(v) => out.push(v),
                Err(_) if torn && i + 1 == lines.len() => {}
                Err(e) => return Err(anyhow!(e).context(format!("bad chain line {}", i + 1))),
            }
        }
        Ok(out)
    }

    pub fn head(&self) -> Result<Option<Head>> {
        Ok(self.entries()?.last().map(|e| Head { seq: e["seq"].as_u64().unwrap_or(0), hash: e["hash"].as_str().unwrap_or(ZERO).to_string() }))
    }

    pub fn append(&self, event: &str, details: Value, now: DateTime<Utc>) -> Result<Head> {
        let _guard = self.lock.lock().unwrap();
        std::fs::create_dir_all(self.dir())?;
        let lock = OpenOptions::new().create(true).write(true).truncate(false).open(self.dir().join("log.lock"))?;
        lock.lock()?;
        let result = self.append_locked(event, details, now);
        let _ = lock.unlock();
        result
    }

    fn recover(&self, now: DateTime<Utc>) -> Result<()> {
        let Ok(bytes) = std::fs::read(&self.path) else { return Ok(()) };
        if bytes.last().is_none_or(|c| *c == b'\n') {
            return Ok(());
        }
        let cut = bytes.iter().rposition(|c| *c == b'\n').map_or(0, |i| i + 1);
        let tail = &bytes[cut..];
        if serde_json::from_slice::<Value>(tail).is_ok() {
            let mut file = OpenOptions::new().append(true).open(&self.path)?;
            file.write_all(b"
")?;
            return file.sync_all().map_err(Into::into);
        }
        let sha = sha_hex(tail);
        let side = self.dir().join(format!("log.jsonl.torn-{}", &sha[..16]));
        std::fs::write(&side, tail)?;
        let file = OpenOptions::new().write(true).open(&self.path)?;
        file.set_len(cut as u64)?;
        file.sync_all()?;
        self.append_locked("chain_recovered", json!({"fragment_sha256": sha, "fragment_bytes": tail.len() as u64, "fragment_file": side.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()}), now)?;
        Ok(())
    }

    fn append_locked(&self, event: &str, details: Value, now: DateTime<Utc>) -> Result<Head> {
        if event != "chain_recovered" {
            self.recover(now)?;
        }
        let prior = self.head()?;
        let (seq, prev) = prior.map_or((0, ZERO.to_string()), |h| (h.seq + 1, h.hash));
        let mut entry = json!({"seq": seq, "recorded_utc": now.format("%Y-%m-%dT%H:%M:%S+00:00").to_string(), "event": event, "details": details, "prev": prev});
        let hash = entry_hash(&entry)?;
        entry["hash"] = Value::String(hash.clone());
        let mut line = canonical(&entry)?;
        line.push('\n');
        let mut file = OpenOptions::new().create(true).append(true).open(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(Head { seq, hash })
    }

    pub fn verify(&self) -> Result<usize> {
        let mut prev = ZERO.to_string();
        let entries = self.entries()?;
        for (i, e) in entries.iter().enumerate() {
            if e["seq"].as_u64() != Some(i as u64) || e["prev"].as_str() != Some(&prev) || e["hash"].as_str() != Some(&entry_hash(e)?) {
                bail!("chain broken at seq {i}");
            }
            prev = e["hash"].as_str().unwrap_or_default().to_string();
        }
        Ok(entries.len())
    }
}

fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match content.len() {
        n if n < 0x80 => out.push(n as u8),
        n if n < 0x100 => out.extend([0x81, n as u8]),
        n => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend(content);
    out
}

fn der_read(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (tag, first) = (*bytes.first()?, *bytes.get(1)?);
    let (len, start): (usize, usize) = match first {
        n if n < 0x80 => (n as usize, 2),
        0x81 => (*bytes.get(2)? as usize, 3),
        0x82 => (((*bytes.get(2)? as usize) << 8) | *bytes.get(3)? as usize, 4),
        _ => return None,
    };
    let end = start.checked_add(len)?;
    Some((tag, bytes.get(start..end)?, bytes.get(end..)?))
}

pub fn timestamp_query(digest: &[u8; 32], nonce: [u8; 8]) -> Vec<u8> {
    let algorithm = der(0x30, &[der(0x06, &SHA256_OID), vec![0x05, 0x00]].concat());
    let imprint = der(0x30, &[algorithm, der(0x04, digest)].concat());
    let mut nonce = nonce;
    nonce[0] &= 0x7f;
    nonce[0] |= 0x40;
    der(0x30, &[der(0x02, &[1]), imprint, der(0x02, &nonce), der(0x01, &[0xff])].concat())
}

pub fn reply_granted(reply: &[u8]) -> bool {
    let status = der_read(reply).filter(|r| r.0 == 0x30).and_then(|r| der_read(r.1)).filter(|s| s.0 == 0x30).and_then(|s| der_read(s.1)).filter(|v| v.0 == 0x02);
    status.is_some_and(|v| matches!(v.1, [0] | [1]))
}

pub fn tsa_label(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority).split(':').next().unwrap_or("tsa");
    host.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect()
}

fn nonce() -> [u8; 8] {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_i64(crate::lake::now_us());
    hasher.finish().to_be_bytes()
}

fn post_query(url: &str, label: &str, query: &[u8]) -> Result<Vec<u8>> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(TSA_TIMEOUT)).build().into();
    let mut response = agent.post(url).header("Content-Type", "application/timestamp-query").send(query).map_err(|e| anyhow!("{label}: {}", e.to_string().replace(url, label)))?;
    let body = response.body_mut().with_config().limit(1 << 20).read_to_vec().map_err(|e| anyhow!("{label}: {}", e.to_string().replace(url, label)))?;
    if !reply_granted(&body) {
        bail!("{label}: timestamp not granted");
    }
    Ok(body)
}

#[derive(Clone, Default)]
pub struct Evidence(Arc<Mutex<View>>);

#[derive(Default)]
struct View {
    last_anchor_utc: Option<String>,
    last_seq: Option<u64>,
    tsa_ok: BTreeMap<String, bool>,
    last_error: Option<String>,
}

impl Evidence {
    pub fn view(&self) -> Value {
        let v = self.0.lock().unwrap();
        json!({"last_anchor_utc": v.last_anchor_utc, "last_seq": v.last_seq, "tsa_ok": v.tsa_ok, "last_error": v.last_error})
    }

    pub fn set_error(&self, error: Option<String>) {
        self.0.lock().unwrap().last_error = error;
    }
}

type Cached = (u64, SystemTime, String);

pub struct Recorder {
    cfg: EvidenceSection,
    data_dir: PathBuf,
    config_path: PathBuf,
    info: Value,
    cache: HashMap<String, Cached>,
    known_config: Option<String>,
    started: bool,
    view: Evidence,
}

fn collect(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, root, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push((rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/"), path));
        }
    }
}

fn prefix_hash(path: &Path, len: u64) -> Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let (mut file, mut buf, mut total) = (std::fs::File::open(path)?.take(len), vec![0u8; 1 << 16], 0u64);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex(&hasher.finalize())))
}

impl Recorder {
    pub fn new(config: &Config, config_path: PathBuf, view: Evidence) -> Self {
        let rooms: Map<String, Value> = config.rooms.iter().map(|r| (r.name.clone(), Value::String(r.nodes.iter().map(u64::to_string).collect::<Vec<_>>().join(",")))).collect();
        let info = json!({"version": env!("CARGO_PKG_VERSION"), "commit": crate::lake::COMMIT, "rooms": rooms});
        Self { cfg: config.evidence.clone(), data_dir: PathBuf::from(&config.data_dir), config_path, info, cache: HashMap::new(), known_config: None, started: false, view }
    }

    fn manifest(&mut self) -> Result<(usize, String, usize, String)> {
        let mut files = Vec::new();
        collect(&self.data_dir.join("raw"), &self.data_dir, &mut files);
        if let Some(name) = self.config_path.file_name() {
            files.push((format!("config/{}", name.to_string_lossy()), self.config_path.clone()));
        }
        files.sort();
        let (mut text, mut changed, mut config_sha) = (String::new(), 0, String::from("none"));
        for (rel, path) in &files {
            let Ok(meta) = std::fs::metadata(path) else { continue };
            let (len, mtime) = (meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            let entry = match self.cache.get(rel).filter(|c| c.0 == len && c.1 == mtime) {
                Some(c) => c.clone(),
                None => {
                    let Ok((got, sha)) = prefix_hash(path, len) else { continue };
                    changed += 1;
                    let fresh = (got, mtime, sha);
                    self.cache.insert(rel.clone(), fresh.clone());
                    fresh
                }
            };
            if rel.starts_with("config/") {
                config_sha = entry.2.clone();
            }
            text.push_str(&format!("{}  {}  {}\n", entry.2, entry.0, rel));
        }
        Ok((text.lines().count(), text, changed, config_sha))
    }

    fn startup(&mut self, chain: &Chain, config_sha: &str, now: DateTime<Utc>) -> Result<()> {
        let last = chain.entries()?.into_iter().rev().find(|e| matches!(e["event"].as_str(), Some("startup" | "config_changed")) && e["details"]["config_sha256"].is_string());
        let previous = last.and_then(|e| e["details"]["config_sha256"].as_str().map(str::to_string));
        let mut details = self.info.clone();
        details["config_sha256"] = json!(config_sha);
        chain.append("startup", details, now)?;
        if let Some(previous) = previous.filter(|p| p != config_sha) {
            chain.append("config_changed", json!({"config_sha256": config_sha, "previous_config_sha256": previous}), now)?;
        }
        self.known_config = Some(config_sha.to_string());
        self.started = true;
        Ok(())
    }

    pub fn run(&mut self, chain: &Chain, now: impl Fn() -> DateTime<Utc>) -> Result<Head> {
        let (files, text, changed, config_sha) = self.manifest()?;
        let now = now();
        if !self.started {
            self.startup(chain, &config_sha, now)?;
        } else if self.known_config.as_deref() != Some(config_sha.as_str()) {
            chain.append("config_changed", json!({"config_sha256": config_sha, "previous_config_sha256": self.known_config.clone().unwrap_or_default()}), now)?;
            self.known_config = Some(config_sha.clone());
        }
        std::fs::create_dir_all(chain.dir())?;
        let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
        let mut name = format!("manifest-{stamp}.sha256");
        let mut file = loop {
            match OpenOptions::new().write(true).create_new(true).open(chain.dir().join(&name)) {
                Ok(file) => break file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => name = format!("manifest-{stamp}-{}.sha256", name.matches('-').count()),
                Err(e) => return Err(e.into()),
            }
        };
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        let head = chain.append("anchor", json!({"manifest": name, "manifest_sha256": sha_hex(text.as_bytes()), "files": files, "changed": changed}), now)?;
        {
            let mut v = self.view.0.lock().unwrap();
            v.last_anchor_utc = Some(now.format("%Y-%m-%dT%H:%M:%SZ").to_string());
            v.last_seq = Some(head.seq);
        }
        self.stamp(chain.dir(), &head);
        Ok(head)
    }

    fn stamp(&self, dir: &Path, head: &Head) {
        let stem = format!("head-{:05}", head.seq);
        let Ok(digest) = unhex(&head.hash) else { return };
        let Ok(digest) = <[u8; 32]>::try_from(digest) else { return };
        let query = timestamp_query(&digest, nonce());
        let _ = std::fs::write(dir.join(format!("{stem}.hash")), format!("{}\n", head.hash));
        let _ = std::fs::write(dir.join(format!("{stem}.tsq")), &query);
        for url in &self.cfg.tsa {
            let label = tsa_label(url);
            let outcome = post_query(url, &label, &query).and_then(|reply| std::fs::write(dir.join(format!("{stem}.{label}.tsr")), reply).map_err(Into::into));
            if let Err(e) = &outcome {
                eprintln!("evidence: {e:#}");
            }
            self.view.0.lock().unwrap().tsa_ok.insert(label, outcome.is_ok());
        }
    }
}

#[derive(Default)]
pub struct Alerts {
    active: BTreeMap<String, (String, String)>,
    seen: BTreeSet<String>,
}

impl Alerts {
    pub fn restore(chain: &Chain) -> Self {
        let mut active = BTreeMap::new();
        for e in chain.entries().unwrap_or_default() {
            let (id, d) = (e["details"]["id"].as_str().unwrap_or_default().to_string(), &e["details"]);
            match e["event"].as_str() {
                Some("alert_raised") => {
                    active.insert(id, (d["title"].as_str().unwrap_or_default().to_string(), d["text"].as_str().unwrap_or_default().to_string()));
                }
                Some("alert_cleared" | "alert_unknown_after_restart") => {
                    active.remove(&id);
                }
                _ => {}
            }
        }
        Self { active, seen: BTreeSet::new() }
    }

    pub fn diff(&mut self, current: &[Value], settled: bool) -> Vec<(&'static str, Value)> {
        let text = |a: &Value, k: &str| a[k].as_str().unwrap_or_default().to_string();
        let mut now: BTreeMap<String, (String, String)> = current.iter().filter(|a| a["id"].is_string()).map(|a| (text(a, "id"), (text(a, "title"), text(a, "text")))).collect();
        self.seen.extend(now.keys().cloned());
        let gone: Vec<_> = self.active.iter().filter(|(id, _)| !now.contains_key(*id)).map(|(id, v)| (id.clone(), v.clone())).collect();
        let mut cleared = Vec::new();
        for (id, (t, x)) in gone {
            if !settled {
                now.insert(id, (t, x));
            } else {
                let event = if self.seen.contains(&id) { "alert_cleared" } else { "alert_unknown_after_restart" };
                cleared.push((event, json!({"id": id, "title": t, "text": x})));
            }
        }
        let raised: Vec<_> = now.iter().filter(|(id, _)| !self.active.contains_key(*id)).map(|(id, (t, x))| ("alert_raised", json!({"id": id, "title": t, "text": x}))).collect();
        self.active = now;
        cleared.into_iter().chain(raised).collect()
    }
}

pub fn config_path() -> PathBuf {
    PathBuf::from(std::env::var("HEATD_CONFIG").unwrap_or_else(|_| "heatd.toml".into()))
}

pub fn spawn(state: AppState) {
    let cfg = state.config.evidence.clone();
    if !cfg.enabled {
        return;
    }
    let chain = Arc::new(Chain::new(cfg.dir_in(&state.config.data_dir).join("log.jsonl")));
    let recorder = Arc::new(Mutex::new(Recorder::new(&state.config, config_path(), state.evidence.clone())));
    if let Err(e) = chain.verify() {
        eprintln!("evidence: chain check failed: {e:#}");
        state.evidence.set_error(Some(format!("chain check failed: {e:#}")));
    }
    let (anchor_chain, interval, view) = (chain.clone(), Duration::from_secs(cfg.interval_min.max(1) * 60), state.evidence.clone());
    let nh = &state.config.node_health;
    let settle = Duration::from_secs_f64((nh.unreachable_min.max(nh.verify_min) + 1.0) * 60.0);
    let started = std::time::Instant::now();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let (recorder, chain) = (recorder.clone(), anchor_chain.clone());
            let outcome = tokio::task::spawn_blocking(move || recorder.lock().unwrap().run(&chain, Utc::now)).await;
            match outcome {
                Ok(Ok(_)) => view.set_error(None),
                Ok(Err(e)) => {
                    eprintln!("evidence: {e:#}");
                    view.set_error(Some(format!("{e:#}")));
                }
                Err(e) => view.set_error(Some(e.to_string())),
            }
        }
    });
    tokio::spawn(async move {
        let mut alerts = Alerts::restore(&chain);
        let mut tick = tokio::time::interval(ALERT_POLL);
        loop {
            tick.tick().await;
            for (event, details) in alerts.diff(&crate::node_health::alerts(&state), started.elapsed() >= settle) {
                if let Err(e) = chain.append(event, details, Utc::now()) {
                    eprintln!("evidence: {e:#}");
                    state.evidence.set_error(Some(format!("{e:#}")));
                }
            }
        }
    });
}
