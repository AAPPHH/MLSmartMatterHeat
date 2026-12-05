use crate::config::Config;
use crate::evidence::*;
use chrono::{TimeZone, Utc};
use serde_json::json;
use std::io::{Read, Write};

fn t(s: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 5, 8, 0, s).unwrap()
}

fn chain_in(dir: &std::path::Path) -> Chain {
    Chain::new(dir.join("evidence").join("log.jsonl"))
}

fn config_for(dir: &std::path::Path, tsa: &str) -> Config {
    Config::parse(&format!("data_dir = '{}'\n[evidence]\ntsa = [{tsa}]\n[[rooms]]\nname = 'küche'\nnodes = [5, 6]\n", dir.display().to_string().replace('\\', "/"))).unwrap()
}

#[test]
fn canonical_matches_python_hash() {
    let entry = json!({"seq": 0, "recorded_utc": "2026-12-05T07:43:00+00:00", "event": "test", "details": {"raum": "küche", "n": 5}, "prev": "0000000000000000000000000000000000000000000000000000000000000000"});
    assert_eq!(canonical(&entry).unwrap(), "{\"details\":{\"n\":5,\"raum\":\"küche\"},\"event\":\"test\",\"prev\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"recorded_utc\":\"2026-12-05T07:43:00+00:00\",\"seq\":0}");
    assert_eq!(entry_hash(&entry).unwrap(), "b77eba1c5e9163f8ace5ab6690d2211c3c3ffe5c8e37db15c74627270b0f1dc0");
    assert_eq!(canonical(&json!({"a": "q\"\\\n\t\u{1}\u{7f}é"})).unwrap(), "{\"a\":\"q\\\"\\\\\\n\\t\\u0001\u{7f}é\"}");
    assert!(canonical(&json!({"x": 1.5})).is_err());
}

#[test]
fn chain_continues_python_entries_and_detects_tampering() {
    let dir = tempfile::tempdir().unwrap();
    let chain = chain_in(dir.path());
    std::fs::create_dir_all(dir.path().join("evidence")).unwrap();
    let first = json!({"seq": 0, "recorded_utc": "2026-12-05T07:43:00+00:00", "event": "test", "details": {"raum": "küche", "n": 5}, "prev": "0".repeat(64), "hash": "b77eba1c5e9163f8ace5ab6690d2211c3c3ffe5c8e37db15c74627270b0f1dc0"});
    std::fs::write(dir.path().join("evidence/log.jsonl"), format!("{}\n", serde_json::to_string(&first).unwrap())).unwrap();
    let head = chain.append("x", json!({"k": "ü"}), t(1)).unwrap();
    assert_eq!(head.seq, 1);
    let second = chain.entries().unwrap()[1].clone();
    assert_eq!(second["prev"], first["hash"]);
    assert_eq!(chain.append("y", json!({}), t(2)).unwrap().seq, 2);
    assert_eq!(chain.verify().unwrap(), 3);
    let path = dir.path().join("evidence/log.jsonl");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("\"k\":\"ü\"", "\"k\":\"u\"")).unwrap();
    assert!(chain.verify().is_err());
}

#[test]
fn timestamp_query_is_der_and_reply_status_parsed() {
    let query = timestamp_query(&[7u8; 32], [0xff; 8]);
    assert_eq!(&query[..13], &[0x30, 0x43, 0x02, 0x01, 0x01, 0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86]);
    assert_eq!(query.len(), 69);
    assert_eq!(&query[query.len() - 3..], &[0x01, 0x01, 0xff]);
    assert!(query[query.len() - 13] == 0x02 && query[query.len() - 12] == 0x08 && query[query.len() - 11] < 0x80);
    assert!(reply_granted(&[0x30, 0x05, 0x30, 0x03, 0x02, 0x01, 0x00]));
    assert!(reply_granted(&[0x30, 0x05, 0x30, 0x03, 0x02, 0x01, 0x01]));
    assert!(!reply_granted(&[0x30, 0x05, 0x30, 0x03, 0x02, 0x01, 0x02]));
    assert!(!reply_granted(b"<html>"));
    assert_eq!(tsa_label("https://freetsa.org/tsr"), "freetsa.org");
    assert_eq!(tsa_label("http://timestamp.digicert.com:80/x"), "timestamp.digicert.com");
}

#[test]
fn anchor_hashes_prefixes_incrementally_and_logs_startup_and_config_changes() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("raw/matter");
    std::fs::create_dir_all(&raw).unwrap();
    std::fs::write(raw.join("2026-12-05.arrows"), b"abcdef").unwrap();
    std::fs::write(dir.path().join("heatd.toml"), "a = 1\n").unwrap();
    let config = config_for(dir.path(), "");
    let chain = chain_in(dir.path());
    let mut rec = Recorder::new(&config, dir.path().join("heatd.toml"), Evidence::default());
    let head = rec.run(&chain, || t(1)).unwrap();
    let entries = chain.entries().unwrap();
    assert_eq!(entries.iter().map(|e| e["event"].as_str().unwrap()).collect::<Vec<_>>(), ["startup", "anchor"]);
    assert_eq!(entries[0]["details"]["rooms"]["küche"], "5,6");
    assert_eq!((entries[1]["details"]["files"].as_u64(), entries[1]["details"]["changed"].as_u64()), (Some(2), Some(2)));
    let name = entries[1]["details"]["manifest"].as_str().unwrap();
    let manifest = std::fs::read_to_string(dir.path().join("evidence").join(name)).unwrap();
    assert!(manifest.contains(&format!("{}  6  raw/matter/2026-12-05.arrows\n", sha_hex(b"abcdef"))));
    assert!(manifest.contains("  6  config/heatd.toml\n"));
    assert_eq!(entries[1]["details"]["manifest_sha256"], sha_hex(manifest.as_bytes()));
    assert!(dir.path().join("evidence").join(format!("head-{:05}.hash", head.seq)).exists());
    rec.run(&chain, || t(2)).unwrap();
    assert_eq!(chain.entries().unwrap().last().unwrap()["details"]["changed"], 0);
    std::fs::OpenOptions::new().append(true).open(raw.join("2026-12-05.arrows")).unwrap().write_all(b"ghi").unwrap();
    std::fs::write(dir.path().join("heatd.toml"), "a = 2\n").unwrap();
    rec.run(&chain, || t(3)).unwrap();
    let events: Vec<_> = chain.entries().unwrap().iter().map(|e| e["event"].as_str().unwrap().to_string()).collect();
    assert_eq!(events, ["startup", "anchor", "anchor", "config_changed", "anchor"]);
    let mut restarted = Recorder::new(&config, dir.path().join("heatd.toml"), Evidence::default());
    std::fs::write(dir.path().join("heatd.toml"), "a = 3\n").unwrap();
    restarted.run(&chain, || t(4)).unwrap();
    let all = chain.entries().unwrap();
    assert_eq!(all[5]["event"], "startup");
    assert_eq!(all[6]["event"], "config_changed");
    assert_eq!(chain.verify().unwrap(), all.len());
}

#[test]
fn alert_diff_raises_and_clears_once_and_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let chain = chain_in(dir.path());
    let a = json!({"id": "x@1", "title": "T", "text": "Thermostat „E1“"});
    let mut alerts = Alerts::default();
    let first = alerts.diff(std::slice::from_ref(&a), true);
    assert_eq!(first.iter().map(|e| e.0).collect::<Vec<_>>(), ["alert_raised"]);
    assert!(alerts.diff(std::slice::from_ref(&a), true).is_empty());
    for (event, details) in first {
        chain.append(event, details, t(1)).unwrap();
    }
    let mut again = Alerts::restore(&chain);
    assert!(again.diff(std::slice::from_ref(&a), true).is_empty());
    let cleared = again.diff(&[], true);
    assert_eq!((cleared[0].0, cleared[0].1["text"].as_str()), ("alert_cleared", Some("Thermostat „E1“")));
}

#[test]
fn stamp_stores_reply_from_tsa_and_records_failure() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/tsr", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        while !data.windows(4).position(|w| w == [13, 10, 13, 10]).is_some_and(|i| data.len() >= i + 4 + 69) {
            let n = s.read(&mut buf).unwrap();
            data.extend_from_slice(&buf[..n]);
        }
        let head = String::from_utf8_lossy(&data).to_lowercase();
        assert!(head.contains("content-type: application/timestamp-query"));
        let body = [0x30u8, 0x05, 0x30, 0x03, 0x02, 0x01, 0x00];
        s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/timestamp-reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).unwrap();
        s.write_all(&body).unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let view = Evidence::default();
    let config = config_for(dir.path(), &format!("'{url}', 'http://localhost:1/x'"));
    let mut rec = Recorder::new(&config, dir.path().join("heatd.toml"), view.clone());
    let head = rec.run(&chain_in(dir.path()), || t(1)).unwrap();
    server.join().unwrap();
    let ev = dir.path().join("evidence");
    assert!(ev.join(format!("head-{:05}.127.0.0.1.tsr", head.seq)).exists() && ev.join(format!("head-{:05}.tsq", head.seq)).exists());
    let state = view.view();
    assert_eq!((state["last_seq"].as_u64(), state["tsa_ok"]["127.0.0.1"].as_bool(), state["tsa_ok"]["localhost"].as_bool()), (Some(head.seq), Some(true), Some(false)));
}

#[test]
fn restart_does_not_clear_alerts_before_settled() {
    let dir = tempfile::tempdir().unwrap();
    let chain = chain_in(dir.path());
    let a = json!({"id": "valve_not_adapted:5@1", "title": "T", "text": "Ad"});
    for (event, details) in Alerts::default().diff(std::slice::from_ref(&a), true) {
        chain.append(event, details, t(1)).unwrap();
    }
    let mut restarted = Alerts::restore(&chain);
    assert!(restarted.diff(&[], false).is_empty());
    assert!(restarted.diff(std::slice::from_ref(&a), true).is_empty());
    assert_eq!(restarted.diff(&[], true)[0].0, "alert_cleared");
    let mut after = Alerts::restore(&chain);
    assert!(after.diff(&[], false).is_empty());
    let unknown = after.diff(&[], true);
    assert_eq!(unknown[0].0, "alert_unknown_after_restart");
    chain.append(unknown[0].0, unknown[0].1.clone(), t(2)).unwrap();
    assert!(Alerts::restore(&chain).diff(&[], true).is_empty());
}

#[test]
fn torn_last_line_is_quarantined_and_chain_continues() {
    let dir = tempfile::tempdir().unwrap();
    let chain = chain_in(dir.path());
    chain.append("a", json!({}), t(1)).unwrap();
    let path = dir.path().join("evidence/log.jsonl");
    std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"{\"seq\":1,\"rec").unwrap();
    assert_eq!(chain.entries().unwrap().len(), 1);
    let head = chain.append("b", json!({}), t(2)).unwrap();
    assert_eq!(head.seq, 2);
    let events: Vec<_> = chain.entries().unwrap().iter().map(|e| e["event"].as_str().unwrap().to_string()).collect();
    assert_eq!(events, ["a", "chain_recovered", "b"]);
    assert_eq!(chain.verify().unwrap(), 3);
    assert!(std::fs::read_dir(dir.path().join("evidence")).unwrap().flatten().any(|f| f.file_name().to_string_lossy().starts_with("log.jsonl.torn-")));
}

#[test]
fn manifest_names_do_not_collide_and_files_counts_lines() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("heatd.toml"), "a = 1\n").unwrap();
    let config = config_for(dir.path(), "");
    let chain = chain_in(dir.path());
    let mut rec = Recorder::new(&config, dir.path().join("heatd.toml"), Evidence::default());
    rec.run(&chain, || t(1)).unwrap();
    rec.run(&chain, || t(1)).unwrap();
    let names: Vec<_> = chain.entries().unwrap().iter().filter(|e| e["event"] == "anchor").map(|e| e["details"]["manifest"].as_str().unwrap().to_string()).collect();
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1]);
    assert!(names.iter().all(|n| dir.path().join("evidence").join(n).exists()));
}

#[test]
fn tsa_label_drops_credentials() {
    assert_eq!(tsa_label("https://user:secret@tsa.example.org:8443/tsr"), "tsa.example.org");
}
