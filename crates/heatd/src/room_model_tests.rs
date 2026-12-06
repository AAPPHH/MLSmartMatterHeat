use crate::room_model::*;
use crate::room_plan::*;
use std::collections::BTreeMap;
use serde_json::Value;

const TOL: f64 = 2e-6;

fn fixture() -> Value {
    serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/room_model_parity.json")).unwrap()).unwrap()
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

fn inputs(fx: &Value, k: usize) -> BTreeMap<String, RoomIn> {
    fx["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            let name = n.as_str().unwrap();
            let i = &fx["inputs"][name];
            let at = |key: &str| num(&i[key][k]);
            let list = |key: &str| i[key][k].as_array().unwrap().iter().map(num).collect::<Vec<f64>>();
            (
                name.to_string(),
                RoomIn { y: at("y"), yv: at("yv"), u: at("u"), sp: at("sp"), tout: at("tout"), wind: at("wind"), rad: at("rad"), night: at("night") > 0.5, ncnt: list("ncnt"), nsum: list("nsum"), ya: list("ya"), co2: at("co2"), rh: at("rh"), th: at("th"), pw: f64::NAN },
            )
        })
        .collect()
}

fn near(a: f64, b: f64, tol: f64, what: &str) {
    assert!((a - b).abs() <= tol * (1.0 + b.abs().min(1e3)), "{what}: {a} vs {b}");
}

fn env(e: &Value) -> Env {
    let list = |key: &str| e[key].as_array().unwrap().iter().map(num).collect::<Vec<f64>>();
    Env {
        tout: num(&e["tout"]),
        wind: num(&e["wind"]),
        rad: num(&e["rad"]),
        night: e["night"].as_bool().unwrap(),
        ncnt: list("ncnt"),
        nsum: list("nsum"),
        target: num(&e["target"]),
        present: num(&e["present"]),
        sp_cur: e["sp_cur"].as_f64(),
        sp_live: num(&e["sp_live"]),
        frost: num(&e["frost"]),
        boost_c: num(&e["boost_c"]),
        boost_ok: e["boost_ok"].as_bool().unwrap(),
        raise_cost: num(&e["raise_cost"]),
        cold_cost: num(&e["cold_cost"]),
        r_grid: num(&e["r_grid"]),
        lag: e["lag"].as_array().map(|l| [num(&l[0]), num(&l[1])]),
        y_last: e["y_last"].as_f64(),
        u_now: e["u_now"].as_f64(),
        now_min: e["now_min"].as_i64().unwrap_or(0),
        q_net: e["q_net"].as_f64(),
        q_app: e["q_app"].as_f64().unwrap_or(0.0),
        pcnn_active: e["pcnn_active"].as_bool().unwrap_or(false),
        probe: e["probe"].as_object().map(|m| ProbeMemo { start: m["start"].as_i64().unwrap(), d: m["d"].as_u64().unwrap() as usize, base: m["base"].as_i64().unwrap(), block_until: m["block_until"].as_i64().unwrap(), target: num(&m["target"]), present: num(&m["present"]), ended: m["ended"].as_bool().unwrap(), unc: num(&m["unc"]), strikes: m["strikes"].as_i64().unwrap() }),
    }
}

fn memo_json(m: &Option<ProbeMemo>) -> Value {
    m.as_ref().map_or(Value::Null, |m| serde_json::json!({"start": m.start, "d": m.d, "base": m.base, "block_until": m.block_until, "target": m.target, "present": m.present, "ended": m.ended, "unc": m.unc, "strikes": m.strikes}))
}

fn compare_plan(got: &PlanOut, want: &Value, what: &str) {
    assert_eq!(got.name, want["name"].as_str().unwrap(), "{what}");
    assert_eq!(got.kind, want["kind"].as_str().unwrap(), "{what}");
    assert_eq!(got.raise, want["raise"].as_bool().unwrap(), "{what}");
    assert_eq!(got.unusable, want["unusable"].as_bool().unwrap(), "{what}");
    assert_eq!(got.probe_min.map(|v| v as f64), want["probe_min"].as_f64(), "{what}");
    assert_eq!(got.boost_min.map(|v| v as f64), want["boost_min"].as_f64(), "{what}");
    assert_eq!(got.probe_event, want["probe_event"].as_str(), "{what}.probe_event");
    assert_eq!(got.probed_min as f64, num(&want["probed_min"]), "{what}.probed_min");
    assert_eq!(memo_json(&got.probe_memo), want["probe_memo"], "{what}.probe_memo");
    assert_eq!(got.n_allowed as f64, num(&want["n_allowed"]), "{what}");
    near(got.coast_min, num(&want["coast_min"]), 5e-6, &format!("{what}.coast_min"));
    match (got.stored_min, want["stored_min"].as_f64()) {
        (Some(g), Some(w)) => near(g, w, 5e-6, &format!("{what}.stored_min")),
        (g, w) => assert_eq!(g, w, "{what}.stored_min"),
    }
    assert_eq!(got.pcnn_active, want["pcnn_active"].as_bool().unwrap(), "{what}.pcnn_active");
    assert_eq!(got.forecast_pcnn.is_nan(), want["forecast_pcnn"].is_null(), "{what}.forecast_pcnn");
    if !got.forecast_pcnn.is_nan() {
        near(got.forecast_pcnn, num(&want["forecast_pcnn"]), 5e-6, &format!("{what}.forecast_pcnn"));
    }
    for (key, v) in [("setpoint", got.setpoint), ("energy", got.energy), ("cold", got.cold), ("raise_cost", got.raise_cost), ("cost_live", got.cost_live), ("total", got.total), ("p_window", got.p_window), ("lam_closed", got.lam_closed),
                     ("lam_open", got.lam_open), ("mass", got.mass), ("air", got.air), ("sensor", got.sensor), ("forecast", got.forecast), ("forecast_phys", got.forecast_phys), ("evoi", got.evoi)] {
        near(v, num(&want[key]), 5e-6, &format!("{what}.{key}"));
    }
}

#[test]
fn filter_and_planner_match_the_python_fixture() {
    let fx = fixture();
    let bundle = Bundle::parse(&fx["bundle"].to_string()).unwrap();
    let mut house = House::new(&bundle);
    let steps = fx["steps"].as_u64().unwrap() as usize;
    let plans = fx["plans"].as_array().unwrap();
    let (mut next_plan, mut nets) = (0, 0);
    for k in 0..steps {
        let outs = house.step(&inputs(&fx, k));
        for (name, out) in &outs {
            let e = &fx["expected"][name];
            assert_eq!(out.ok, e["ok"][k].as_bool().unwrap(), "{name} ok at {k}");
            if out.ok {
                for (key, got) in [("m", out.m), ("a", out.a), ("lam", out.lam), ("lam_std", out.lam_std), ("p_window", out.p_window), ("p_supply", out.p_supply)] {
                    near(got, num(&e[key][k]), TOL, &format!("{name}.{key} at {k}"));
                }
            }
        }
        while next_plan < plans.len() && plans[next_plan]["step"].as_u64().unwrap() as usize == k {
            let p = &plans[next_plan];
            next_plan += 1;
            let name = p["room"].as_str().unwrap();
            let f = &house.rooms[name];
            let feat = &p["feat"];
            let q = f.pcnn_q(&inputs(&fx, k)[name], num(&feat["hour"]), feat["weekend"].as_bool().unwrap(), num(&feat["present"]), num(&feat["coffee"]));
            assert_eq!(q.is_some(), p["env"]["q_net"].is_number(), "net presence {name} at {k}");
            if let Some(q) = q {
                near(q, num(&p["env"]["q_net"]), 1e-6, &format!("q_net {name} at {k}"));
                nets += 1;
            }
            let got = plan(&f.par, &bundle.shock, &f.comps, house.w[1], &Env { q_net: q, ..env(&p["env"]) });
            compare_plan(&got, &p["out"], &format!("plan {name} at {k}"));
        }
    }
    assert_eq!(next_plan, plans.len());
    assert!(nets > 100 && plans.iter().any(|p| p["out"]["pcnn_active"] == true) && plans.iter().any(|p| p["out"]["pcnn_active"] == false && p["env"]["q_net"].is_number()));
    let cases = fx["plan_cases"].as_array().unwrap();
    assert!(cases.iter().any(|c| c["out"]["probe_event"] == "start") && cases.iter().any(|c| c["out"]["probe_event"] == "end") && cases.iter().any(|c| c["out"]["probe_event"] == "abort") && cases.iter().any(|c| c["out"]["unusable"] == true));
    for (i, c) in cases.iter().enumerate() {
        let name = c["room"].as_str().unwrap();
        let comps: Vec<Comp> = c["comps"].as_array().unwrap().iter().map(|x| {
            let list = |key: &str| x[key].as_array().unwrap().iter().map(num).collect::<Vec<f64>>();
            let (xs, ps) = (list("x"), list("p"));
            Comp { mu: num(&x["mu"]), x: [xs[0], xs[1], xs[2]], p: ps.try_into().unwrap() }
        }).collect();
        let got = plan(&house.rooms[name].par, &bundle.shock, &comps, num(&c["p_supply"]), &env(&c["env"]));
        compare_plan(&got, &c["out"], &format!("case {i} {}", c["script"]));
    }
    assert!(cases.iter().any(|c| c["out"]["pcnn_active"] == true && c["out"]["forecast_pcnn"].is_number()));
    let want: Vec<(String, String, u64)> = fx["resets"].as_array().unwrap().iter().map(|r| (r["room"].as_str().unwrap().to_string(), r["cause"].as_str().unwrap().to_string(), r["step"].as_u64().unwrap())).collect();
    let mut got: Vec<(String, String, u64)> = house.resets.iter().map(|r| (r.room.clone(), r.cause.to_string(), r.step)).collect();
    let mut want_sorted = want;
    want_sorted.sort();
    got.sort();
    assert_eq!(got, want_sorted);
    assert!(!want_sorted.is_empty());
}

fn app_bundle(eta: f64) -> Bundle {
    let mut b = fixture()["bundle"].clone();
    b["rooms"]["kueche"]["appliance"] = serde_json::json!({"eta": eta, "tau_min": 30.0});
    Bundle::parse(&b.to_string()).unwrap()
}

fn app_inputs(fx: &Value, k: usize, pw: f64) -> BTreeMap<String, RoomIn> {
    let mut row = inputs(fx, k);
    row.get_mut("kueche").unwrap().pw = pw;
    row
}

#[test]
fn appliance_input_matches_the_python_fixture_including_a_stale_stretch() {
    let fx = fixture();
    let app = &fx["appliance"];
    let mut raw = fx["bundle"].clone();
    raw["rooms"]["kueche"]["appliance"] = app["doc"].clone();
    let bundle = Bundle::parse(&raw.to_string()).unwrap();
    let mut house = House::new(&bundle);
    let want = &app["expected"];
    for k in 0..app["steps"].as_u64().unwrap() as usize {
        let out = house.step(&app_inputs(&fx, k, num(&app["pw"][k])))["kueche"];
        assert_eq!(out.ok, want["ok"][k].as_bool().unwrap(), "ok at {k}");
        if out.ok {
            near(out.m, num(&want["m"][k]), TOL, &format!("m at {k}"));
            near(out.a, num(&want["a"][k]), TOL, &format!("a at {k}"));
        }
        near(house.rooms["kueche"].q_app(), num(&want["q_app"][k]), TOL, &format!("q_app at {k}"));
        if let (Some(p), true) = (app["plan"].as_object(), k as u64 == app["plan"]["step"].as_u64().unwrap()) {
            let f = &house.rooms["kueche"];
            let e = Env { q_app: f.q_app(), ..env(&app["plan"]["env"]) };
            assert!(e.q_app > 0.5, "the plan step sits inside the running stretch");
            compare_plan(&plan(&f.par, &bundle.shock, &f.comps, house.w[1], &e), &p["out"], "appliance plan");
        }
    }
    assert!(num(&want["q_app"][150]) > 1.0 && num(&want["q_app"][230]) == 0.0 && num(&want["q_app"][59]) == 0.0);
}

#[test]
fn appliance_power_heats_the_air_by_eta_times_power_and_stale_or_absent_power_adds_nothing() {
    let fx = fixture();
    let run = |bundle: &Bundle, pw: &dyn Fn(usize) -> f64| {
        let mut house = House::new(bundle);
        let mut air = Vec::new();
        for k in 0..40 {
            let mut row = app_inputs(&fx, k, pw(k));
            let r = row.get_mut("kueche").unwrap();
            (r.y, r.yv, r.co2, r.rh, r.th) = (if k == 0 { 20.0 } else { f64::NAN }, f64::NAN, f64::NAN, f64::NAN, f64::NAN);
            r.ya.iter_mut().for_each(|v| *v = f64::NAN);
            air.push(house.step(&row)["kueche"].a);
        }
        (air, house.rooms["kueche"].q_app())
    };
    let plain = Bundle::parse(&fixture()["bundle"].to_string()).unwrap();
    let (base, _) = run(&plain, &|_| f64::NAN);
    let (old_with_power, q_old) = run(&plain, &|_| 2.0);
    assert_eq!((old_with_power, q_old), (base.clone(), 0.0), "a bundle without the block ignores the power");
    let eta = 1.8;
    let with = app_bundle(eta);
    let (hot, q) = run(&with, &|_| 2.0);
    near(hot[1] - base[1], eta * 2.0 / 60.0, 1e-9, "first minute of heat");
    near(q, eta * 2.0, 1e-12, "q_app is eta times the held power");
    assert!(hot[39] - base[39] > hot[1] - base[1]);
    let (none, q_none) = run(&with, &|_| f64::NAN);
    assert_eq!((none, q_none), (base.clone(), 0.0), "no reading gives no input");
    let (gone, q_gone) = run(&with, &|k| if k < 10 { 2.0 } else { f64::NAN });
    assert_eq!(q_gone, 0.0, "a reading gone stale resets the input to zero");
    assert!(gone[9] - base[9] > 0.0);
    let (neg, _) = run(&with, &|_| -5.0);
    assert_eq!(neg, base, "a negative reading adds no heat");
}

#[test]
fn appliance_block_is_validated_and_old_bundles_still_load() {
    assert!(Bundle::parse(&fixture()["bundle"].to_string()).is_ok());
    for (eta, tau) in [(-0.1, 30.0), (1.0, 0.0), (f64::NAN, 30.0)] {
        let mut b = base_bundle();
        b["rooms"]["kueche"]["appliance"] = serde_json::json!({"eta": eta, "tau_min": tau});
        assert!(Bundle::parse(&b.to_string()).is_err(), "{eta} {tau}");
    }
    let mut b = base_bundle();
    b["rooms"]["kueche"]["appliance"] = serde_json::json!({"eta": 1.0});
    assert!(Bundle::parse(&b.to_string()).is_err());
}

fn base_bundle() -> Value {
    fixture()["bundle"].clone()
}

#[test]
fn loader_rejects_bad_bundles() {
    let mut b = base_bundle();
    assert!(Bundle::parse(&b.to_string()).is_ok());
    b["kind"] = "window_room_channels".into();
    assert!(Bundle::parse(&b.to_string()).is_err());
    for (path, bad) in [("shock/p_jump", 1.5), ("shock/p_jump", 0.0), ("house/p_up", 1.0), ("house/p_supply0", -0.1), ("shock/lambda_w", 1.0), ("shock/lambda_jump", 0.9), ("shock/tau_l", 0.0), ("shock/q_calm", -1.0)] {
        let mut b = base_bundle();
        *b.pointer_mut(&format!("/{path}")).unwrap() = bad.into();
        assert!(Bundle::parse(&b.to_string()).is_err(), "{path}={bad}");
    }
    let mut b = base_bundle();
    b["rooms"]["kueche"]["params"]["a1"] = Value::Null;
    assert!(Bundle::parse(&b.to_string()).is_err());
    let mut b = base_bundle();
    b["rooms"]["kueche"]["params"]["w"] = 1.5.into();
    assert!(Bundle::parse(&b.to_string()).is_err());
    for (path, bad) in [
        ("house/trv_grid", Value::from(-0.5)),
        ("house/trv_floor", Value::Null),
        ("rooms/kueche/air", serde_json::json!([{"node": 11, "noise": 0.0}])),
        ("rooms/kueche/effort", serde_json::json!({"sigma": -1.0, "steady_u": 0.05})),
        ("rooms/kueche/effort", serde_json::json!({"sigma": 0.1})),
        ("rooms/schlafzimmer/co2/k", Value::from(-0.1)),
        ("rooms/schlafzimmer/co2/win_min", Value::from(0.0)),
        ("rooms/schlafzimmer/co2/win_min", Value::from(2.5)),
        ("rooms/schlafzimmer/co2/out", Value::Null),
        ("rooms/schlafzimmer/hum/rh_out", Value::from(120.0)),
        ("rooms/schlafzimmer/hum/sigma_up", Value::Null),
    ] {
        let mut b = base_bundle();
        *b.pointer_mut(&format!("/{path}")).unwrap() = bad.clone();
        assert!(Bundle::parse(&b.to_string()).is_err(), "{path}={bad}");
    }
    let mut b = base_bundle();
    for room in b["rooms"].as_object_mut().unwrap().values_mut() {
        for key in ["air", "effort", "co2", "hum"] {
            room.as_object_mut().unwrap().remove(key);
        }
    }
    b["house"].as_object_mut().unwrap().remove("trv_grid");
    assert!(Bundle::parse(&b.to_string()).is_ok(), "a bundle without observation blocks still loads");
    let mut b = base_bundle();
    b["rooms"] = serde_json::json!({});
    assert!(Bundle::parse(&b.to_string()).is_err());
}

#[test]
fn newest_valid_bundle_wins_and_broken_ones_are_skipped() {
    let dir = std::env::temp_dir().join(format!("room_model_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (name, text) in [("20261101T000000Z", base_bundle().to_string()), ("20261102T000000Z", "{".to_string()), ("not-a-timestamp", base_bundle().to_string())] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("bundle.json"), text).unwrap();
    }
    let loaded = try_load(dir.to_str().unwrap()).unwrap();
    assert_eq!(loaded.version, "20261101T000000Z");
    assert!(try_load(dir.join("missing").to_str().unwrap()).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn observation_primitives_match_the_python_checks() {
    use crate::room_obs::{abs_hum, bin_prob, trv_update};
    let fx = fixture();
    let c = &fx["checks"];
    for b in c["bin"].as_array().unwrap() {
        near(bin_prob(num(&b[0]), num(&b[1])), num(&b[2]), 1e-12, "bin_prob");
    }
    for h in c["abs_hum"].as_array().unwrap() {
        near(abs_hum(num(&h[0]), num(&h[1])), num(&h[2]), 1e-12, "abs_hum");
    }
    for t in c["trv"].as_array().unwrap() {
        let (yhat, p0) = (num(&t["yhat"]), num(&t["p0"]));
        let (mut x, mut p) = ([yhat, yhat, 1.0], [p0, 0.01, 0.0, 0.01, p0, 0.0, 0.0, 0.0, 0.02]);
        let noise = 0.15f64.powi(2);
        let (ll, s) = trv_update(&mut x, &mut p, [0.3, 0.7, 0.0], num(&t["y"]), yhat, noise, 0.5, 0.25, 0.5f64.powi(2) / 12.0 + noise);
        near(ll, num(&t["ll"]), 1e-9, "trv ll");
        near(s, num(&t["s"]), 1e-9, "trv s");
        for i in 0..3 {
            near(x[i], num(&t["x"][i]), 1e-9, "trv x");
        }
        for i in 0..9 {
            near(p[i], num(&t["p"][i]), 1e-9, "trv p");
        }
    }
}

#[test]
fn repeated_identical_readings_keep_the_sensor_variance_on_the_grid_scale() {
    use crate::room_obs::{obs_update, trv_update};
    let (w, noise) = (0.3, 0.15f64.powi(2));
    let sd = |p: &[f64; 9]| (w * w * p[0] + 2.0 * w * (1.0 - w) * p[1] + (1.0 - w).powi(2) * p[4]).sqrt();
    let (mut x, mut p) = ([20.0, 20.0, 1.0], [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.01]);
    let (mut xg, mut pg) = (x, p);
    let mut ll = 0.0;
    for _ in 0..60 {
        let yhat = w * x[0] + (1.0 - w) * x[1];
        ll = trv_update(&mut x, &mut p, [w, 1.0 - w, 0.0], 20.0, yhat, noise, 0.5, 0.25, 0.25 / 12.0 + noise).0;
        let innovation = 20.0 - (w * xg[0] + (1.0 - w) * xg[1]);
        obs_update(&mut xg, &mut pg, [w, 1.0 - w, 0.0], innovation, 0.25 / 12.0 + noise);
    }
    let floor = (0.25f64 * 0.25 / 12.0).sqrt();
    assert!(sd(&p) > 0.95 * floor && sd(&p) < 1.3 * floor && sd(&pg) < 0.5 * sd(&p) && ll > -0.2 && ll <= 0.0, "{} {} {ll}", sd(&p), sd(&pg));
}

#[test]
fn nan_state_resets_with_a_record_and_never_propagates() {
    let fx = fixture();
    let bundle = Bundle::parse(&fx["bundle"].to_string()).unwrap();
    let mut house = House::new(&bundle);
    for k in 0..300 {
        for (name, out) in house.step(&inputs(&fx, k)) {
            if out.ok {
                assert!([out.m, out.a, out.lam, out.lam_std, out.p_window, out.p_supply].iter().all(|v| v.is_finite()), "{name} at {k}");
            }
        }
    }
    assert!(house.resets.is_empty());
    house.rooms.get_mut("kueche").unwrap().corrupt_for_test();
    let outs = house.step(&inputs(&fx, 300));
    assert!(house.resets.iter().any(|r| r.room == "kueche" && r.cause == "nan"));
    assert!(!house.resets.is_empty());
    for k in 301..360 {
        for out in house.step(&inputs(&fx, k)).values().filter(|o| o.ok) {
            assert!([out.m, out.a, out.lam].iter().all(|v| v.is_finite()));
        }
    }
    drop(outs);
}

#[test]
fn erf_matches_reference_values() {
    for (x, want) in [(0.0, 0.0), (0.5, 0.5204998778), (1.0, 0.8427007929), (-1.5, -0.9661051465), (3.0, 0.9999779095)] {
        assert!((erf_as(x) - want).abs() < 2e-7, "{x}");
    }
    assert!((norm_cdf(0.0) - 0.5).abs() < 1e-9);
}

pub(crate) fn preset_env() -> Env {
    Env { tout: -5.0, wind: 3.0, rad: 0.0, night: false, ncnt: vec![], nsum: vec![], target: 21.0, present: 1.0, sp_cur: Some(21.0), sp_live: 21.0, frost: 7.0, boost_c: 24.0, boost_ok: false, raise_cost: 15.0, cold_cost: 1.0, r_grid: 0.25 / 12.0, lag: None, y_last: None, u_now: None, now_min: 0, probe: None, q_net: None, pcnn_active: false, q_app: 0.0 }
}

pub(crate) fn comps_at(m: f64, a: f64, lam: f64, p: f64) -> Vec<Comp> {
    (0..4).map(|_| Comp { mu: 0.25, x: [m, a, lam], p: [0.01, 0.0, 0.0, 0.0, 0.01, 0.0, 0.0, 0.0, p] }).collect()
}

pub(crate) fn preset_rig(lambda_jump: f64) -> (RoomPar, Shock) {
    let bundle = Bundle::parse(&base_bundle().to_string()).unwrap();
    (RoomPar::new(&bundle.rooms["kueche"]), Shock { lambda_jump, ..bundle.shock })
}

#[test]
fn preset_costs_drop_to_frost_for_an_open_window_and_heat_a_closed_cold_room() {
    for lam in [3.0, 6.0] {
        let (par, shock) = preset_rig(lam);
        let open = plan(&par, &shock, &comps_at(17.0, 16.0, lam, 1e-4), 1.0, &preset_env());
        assert!(open.p_window > 0.99 && open.kind == "frost" && open.setpoint == 7.0 && !open.raise, "{lam} {open:?}");
        assert!(open.cold < 1e-6 && open.total < open.cost_live);
    }
    let (par, shock) = preset_rig(3.0);
    let cold = plan(&par, &shock, &comps_at(17.0, 16.0, 1.0, 1e-4), 1.0, &preset_env());
    assert!(cold.p_window < 0.01 && cold.kind != "frost" && cold.setpoint >= 21.0, "{cold:?}");
    let warm = plan(&par, &shock, &comps_at(23.0, 22.5, 1.0, 1e-4), 1.0, &preset_env());
    assert!(warm.p_window < 0.01 && !warm.raise && warm.setpoint <= 21.0, "{warm:?}");
}

#[test]
fn half_window_probability_probes_and_certainty_does_not() {
    let (par, shock) = preset_rig(6.0);
    let half = plan(&par, &shock, &comps_at(21.0, 20.5, 2.0, 1e-2), 1.0, &preset_env());
    assert!((half.p_window - 0.5).abs() < 1e-6 && half.kind == "probe" && matches!(half.probe_min, Some(10 | 20 | 30)) && half.setpoint == 7.0 && !half.raise && half.raise_cost == 0.0 && half.evoi > 15.0 && half.probe_event == Some("start"), "{half:?}");
    let cold = plan(&par, &shock, &comps_at(17.0, 16.0, 2.0, 1e-2), 1.0, &preset_env());
    assert!(cold.kind != "probe" && cold.setpoint > 7.0, "{cold:?}");
    for lam in [1.0, 6.0] {
        let sure = plan(&par, &shock, &comps_at(21.0, 20.5, lam, 1e-4), 1.0, &preset_env());
        assert!(sure.kind != "probe" && sure.evoi == 0.0, "{sure:?}");
    }
}

#[test]
fn close_probe_is_a_decrease_without_raise_penalty() {
    let (par, shock) = preset_rig(6.0);
    for cur in [21.0, 18.0] {
        let env = Env { sp_cur: Some(cur), sp_live: cur, ..preset_env() };
        let p = plan(&par, &shock, &comps_at(21.0, 20.5, 2.0, 1e-2), 1.0, &env);
        assert!(p.kind == "probe" && p.raise_cost == 0.0 && !p.raise && p.setpoint == 7.0, "{cur} {p:?}");
    }
}

#[test]
fn storage_coast_and_stored_heat() {
    let (par, shock) = preset_rig(6.0);
    let at = |m: f64, a: f64, env: &Env| plan(&par, &shock, &comps_at(m, a, 1.0, 1e-4), 1.0, env);
    let cold = at(17.0, 17.0, &preset_env());
    assert!(cold.coast_min == 0.0 && cold.stored_min.unwrap() < 0.0, "{cold:?}");
    let warm = at(30.0, 22.0, &preset_env());
    let hot = at(40.0, 25.0, &preset_env());
    assert!(warm.coast_min > 0.0 && warm.stored_min.unwrap() > 0.0, "{warm:?}");
    assert!(hot.coast_min > warm.coast_min && hot.stored_min.unwrap() > warm.stored_min.unwrap());
    let mild = at(23.0, 21.0, &Env { tout: 21.0, wind: 0.0, ..preset_env() });
    assert_eq!(mild.coast_min, crate::room_plan::COAST_CAP as f64, "{mild:?}");
}

fn run_probe(steps: &[(i64, f64, Env)], comps: &[Vec<Comp>]) -> Vec<PlanOut> {
    let (par, shock) = preset_rig(6.0);
    let mut memo = None;
    steps.iter().zip(comps).map(|((t, _, env), c)| {
        let p = plan(&par, &shock, c, 1.0, &Env { now_min: *t, probe: memo.clone(), ..env.clone() });
        memo = p.probe_memo.clone();
        p
    }).collect()
}

#[test]
fn probe_runs_to_its_end_is_reported_once_and_is_not_repeated_immediately() {
    let half = comps_at(21.0, 20.5, 2.0, 1e-2);
    let steps: Vec<(i64, f64, Env)> = (0..13).map(|i| (i * 5, 21.0, preset_env())).collect();
    let seq = run_probe(&steps, &vec![half; 13]);
    assert_eq!((seq[0].kind, seq[0].probe_event, seq[0].probe_min), ("probe", Some("start"), Some(10)));
    assert_eq!((seq[1].kind, seq[1].probe_event, seq[1].probe_min), ("probe", None, Some(5)));
    assert!(seq[2].kind != "probe" && seq[2].probe_event == Some("end") && seq[2].probed_min == 10);
    assert!(seq[3].kind != "probe");
    let starts: Vec<usize> = (0..seq.len()).filter(|&i| seq[i].probe_event == Some("start")).collect();
    assert!(starts.len() >= 2 && starts[1] - starts[0] >= 4, "{starts:?}");
}

#[test]
fn probe_stops_when_target_changes_or_the_window_resolves_or_the_fit_is_unusable() {
    let half = comps_at(21.0, 20.5, 2.0, 1e-2);
    let sure = comps_at(21.0, 20.5, 1.0, 1e-4);
    let base = preset_env();
    for (env, comps) in [(Env { target: 19.0, ..base.clone() }, half.clone()), (base.clone(), sure), (Env { target: 40.0, ..base.clone() }, half.clone()), (Env { present: 0.0, ..base.clone() }, half.clone())] {
        let steps = [(0, 0.0, base.clone()), (5, 0.0, env.clone()), (10, 0.0, env)];
        let seq = run_probe(&steps, &[half.clone(), comps.clone(), comps]);
        assert_eq!(seq[0].probe_event, Some("start"));
        assert!(seq[1].probe_event == Some("abort") && seq[1].probed_min == 5 && seq[1].kind != "probe" && seq[2].probe_event.is_none(), "{:?}", seq[1]);
    }
}

#[test]
fn terminal_cost_keeps_an_occupied_cold_room_off_frost_and_an_empty_one_on_frost() {
    let (par, shock) = preset_rig(6.0);
    let cold = comps_at(17.0, 16.0, 1.0, 1e-4);
    let full = plan(&par, &shock, &cold, 1.0, &preset_env());
    let empty = plan(&par, &shock, &cold, 1.0, &Env { present: 0.0, ..preset_env() });
    assert!(full.kind != "frost" && full.setpoint > 7.0, "{full:?}");
    assert!(empty.kind == "frost" && empty.cold == 0.0, "{empty:?}");
    let none = plan(&par, &shock, &cold, 0.0, &preset_env());
    assert!(none.total.is_finite() && none.cold.is_finite());
}

#[test]
fn fit_is_unusable_when_the_supply_cannot_reach_the_target_or_the_bundle_says_so() {
    let (par, shock) = preset_rig(3.0);
    let high = plan(&par, &shock, &comps_at(17.0, 16.0, 1.0, 1e-4), 1.0, &Env { target: 40.0, sp_live: 40.0, sp_cur: Some(40.0), ..preset_env() });
    assert!(high.kind == "fit_unusable" && high.unusable && high.setpoint == 40.0 && !high.raise && high.probe_min.is_none(), "{high:?}");
    let mut doc = base_bundle();
    doc["rooms"]["kueche"]["unusable"] = true.into();
    let bundle = Bundle::parse(&doc.to_string()).unwrap();
    let flagged = plan(&RoomPar::new(&bundle.rooms["kueche"]), &bundle.shock, &comps_at(17.0, 16.0, 1.0, 1e-4), 1.0, &preset_env());
    assert!(flagged.kind == "fit_unusable", "{flagged:?}");
}

#[test]
fn the_net_matches_the_python_reference_and_non_finite_inputs_give_zero() {
    let fx = fixture();
    let bundle = Bundle::parse(&fx["bundle"].to_string()).unwrap();
    let net = bundle.rooms["kueche"].pcnn.clone().unwrap();
    let mut finite = 0;
    for (i, c) in fx["net_cases"].as_array().unwrap().iter().enumerate() {
        let r = &c["raw"];
        let row = crate::room_obs::feature_row(num(&r["hour"]), r["weekend"].as_bool().unwrap(), num(&r["rad"]), num(&r["tout"]), num(&r["present"]), num(&r["co2_rate"]), num(&r["hum_rate"]), num(&r["coffee"]));
        for (j, want) in c["row"].as_array().unwrap().iter().enumerate() {
            if want.is_null() {
                assert!(row[j].is_nan(), "case {i} feature {j}");
            } else {
                near(row[j], num(want), 1e-12, &format!("case {i} feature {j}"));
            }
        }
        let q = net.q(&row);
        near(q, num(&c["q"]), 1e-12, &format!("case {i} q"));
        assert!(q.abs() <= net.qmax);
        finite += usize::from(row.iter().all(|v| v.is_finite()) && q != 0.0);
        if !row.iter().all(|v| v.is_finite()) {
            assert_eq!(q, 0.0, "case {i}: a missing required input switches the net off");
        }
    }
    assert!(finite > 20);
    let mut row = crate::room_obs::feature_row(12.0, false, 100.0, 5.0, 1.0, f64::NAN, f64::NAN, 0.0);
    assert_eq!((row[6], row[7], row[8], row[9]), (0.0, 0.0, 0.0, 0.0));
    assert_ne!(net.q(&row), 0.0);
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for i in 0..row.len() {
            let keep = row[i];
            row[i] = bad;
            assert_eq!(net.q(&row), 0.0);
            row[i] = keep;
        }
    }
}

#[test]
fn the_loader_validates_the_net_block_and_accepts_bundles_without_one() {
    let mut b = base_bundle();
    assert!(Bundle::parse(&b.to_string()).is_ok());
    for (path, bad) in [
        ("rooms/kueche/pcnn/qmax", Value::from(-1.0)),
        ("rooms/kueche/pcnn/qmax", Value::Null),
        ("rooms/kueche/pcnn/sd/0", Value::from(0.0)),
        ("rooms/kueche/pcnn/w2/1", Value::Null),
        ("rooms/kueche/pcnn/b2", Value::Null),
        ("rooms/kueche/pcnn/w1/2", serde_json::json!([1.0, 2.0])),
        ("rooms/kueche/pcnn/mu", serde_json::json!([0.0])),
        ("rooms/kueche/pcnn/features", serde_json::json!(["sin_hour"])),
        ("pcnn/features", serde_json::json!(["x"])),
        ("pcnn/coffee_on_mw", Value::from(-1.0)),
    ] {
        let mut b = base_bundle();
        *b.pointer_mut(&format!("/{path}")).unwrap() = bad.clone();
        assert!(Bundle::parse(&b.to_string()).is_err(), "{path}={bad}");
    }
    let mut swapped = base_bundle();
    swapped["rooms"]["kueche"]["pcnn"]["features"].as_array_mut().unwrap().swap(0, 1);
    assert!(Bundle::parse(&swapped.to_string()).is_err());
    for room in b["rooms"].as_object_mut().unwrap().values_mut() {
        room.as_object_mut().unwrap().remove("pcnn");
    }
    b.as_object_mut().unwrap().remove("pcnn");
    let plain = Bundle::parse(&b.to_string()).unwrap();
    assert!(plain.pcnn.is_none() && plain.rooms.values().all(|r| r.pcnn.is_none()));
    let (house, mut none) = (House::new(&plain), None);
    for f in house.rooms.values() {
        none = f.pcnn_q(&RoomIn::blank(1), 12.0, false, 1.0, 0.0);
    }
    assert!(none.is_none());
}

const GOLDEN_CASES: [(&str, f64); 3] = [("h1", 1.0), ("h60", 1.0 / 60.0), ("h300", 300.0 / 3600.0)];
const GOLDEN_LAMS: [(&str, f64); 2] = [("l1", 1.0), ("l17", 1.7)];
const G_U: [f64; 6] = [0.0, 0.5, 1.0, 0.8, 0.2, 1.0];
const G_TOUT: [f64; 6] = [-5.0, -4.5, 2.0, 8.0, 12.0, -10.0];
const G_WIND: [f64; 6] = [0.0, 3.0, 5.0, 1.5, 8.0, 10.0];
const G_RAD: [f64; 6] = [0.0, 0.0, 350.0, 120.0, 0.0, 700.0];
const G_NIGHT: [bool; 6] = [true, true, false, false, true, false];
const G_NCNT: [[f64; 2]; 6] = [[1.0, 2.0], [1.0, 2.0], [1.0, 2.0], [0.0, 2.0], [1.0, 1.0], [2.0, 2.0]];
const G_NSUM: [[f64; 2]; 6] = [[19.5, 41.0], [19.6, 41.5], [20.0, 42.0], [0.0, 40.5], [18.0, 21.0], [39.0, 42.0]];
const G_Y: [f64; 6] = [20.4, 20.1, f64::NAN, 20.3, 20.9, 21.4];

fn golden_par() -> RoomPar {
    let doc = serde_json::json!({"node": 1, "params": {"a1": 8.0, "a2": 2.0, "b1": 0.6, "b2": 0.5, "b3": 0.04, "b4": 0.3, "w": 0.7, "ts": 55.0, "ts_night": 50.0},
        "c": {"ceil": 0.08, "wall": 0.15}, "neighbours": {}, "valve_gain": 1.0, "noise_r": 0.15, "p0": 0.5, "q_r": 0.02, "q_a": 0.05});
    RoomPar::new(&serde_json::from_value::<RoomDoc>(doc).unwrap())
}

fn golden_compute(h: f64, lam: f64) -> Value {
    let par = golden_par();
    let terms: Vec<[f64; 7]> = (0..6).map(|k| {
        let (cn, cs) = par.coupling(&G_NCNT[k], &G_NSUM[k]);
        par.terms(lam, G_U[k], G_TOUT[k], G_WIND[k], G_RAD[k], G_NIGHT[k], cn, cs, h)
    }).collect();
    let mut roll = vec![[20.5, 19.5]];
    for t in &terms {
        let [m, a] = *roll.last().unwrap();
        roll.push([t[0] * m + t[1] * a + t[4], t[2] * m + t[3] * a + t[5]]);
    }
    let (w, r, q) = (par.p.w, par.noise_r.powi(2), [par.q_r * h, par.q_a * h]);
    let first = G_Y.iter().copied().find(|v| v.is_finite()).unwrap();
    let (mut x, mut p) = ([first, first, 1.0], [par.p0, 0.0, 0.0, 0.0, par.p0, 0.0, 0.0, 0.0, 0.0]);
    let (mut vs, mut ss, mut xs, mut ps) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (k, t) in terms.iter().enumerate() {
        if G_Y[k].is_finite() {
            let v = G_Y[k] - (w * x[0] + (1.0 - w) * x[1]);
            vs.push(v);
            ss.push(crate::room_obs::obs_update(&mut x, &mut p, [w, 1.0 - w, 0.0], v, r));
        }
        xs.push([x[0], x[1]]);
        ps.push([p[0], p[1], p[4]]);
        let tp = [t[0] * p[0] + t[1] * p[3], t[0] * p[1] + t[1] * p[4], t[2] * p[0] + t[3] * p[3], t[2] * p[1] + t[3] * p[4]];
        let np = [tp[0] * t[0] + tp[1] * t[1] + q[0], tp[0] * t[2] + tp[1] * t[3], tp[2] * t[2] + tp[3] * t[3] + q[1]];
        x = [t[0] * x[0] + t[1] * x[1] + t[4], t[2] * x[0] + t[3] * x[1] + t[5], 1.0];
        p = [np[0], np[1], 0.0, np[1], np[2], 0.0, 0.0, 0.0, 0.0];
    }
    serde_json::json!({"terms": terms, "roll": roll, "kal": {"v": vs, "s": ss, "x": xs, "p": ps}})
}

fn golden_flat(v: &Value, out: &mut Vec<f64>) {
    match v {
        Value::Array(a) => a.iter().for_each(|e| golden_flat(e, out)),
        Value::Object(o) => o.values().for_each(|e| golden_flat(e, out)),
        _ => out.push(v.as_f64().unwrap()),
    }
}

#[test]
fn room_model_golden_terms_rollout_and_kalman_are_frozen() {
    let want: Value = serde_json::from_str(GOLDEN).unwrap();
    for (hn, h) in GOLDEN_CASES {
        for (ln, lam) in GOLDEN_LAMS {
            let key = format!("{hn}_{ln}");
            let (mut got, mut exp) = (Vec::new(), Vec::new());
            golden_flat(&golden_compute(h, lam), &mut got);
            golden_flat(&want[&key], &mut exp);
            assert_eq!(got.len(), exp.len(), "{key} length");
            let rtol = if hn == "h1" { 1e-12 } else { 0.0 };
            for (i, (g, e)) in got.iter().zip(&exp).enumerate() {
                assert!((g - e).abs() <= 1e-9 + rtol * e.abs(), "{key}[{i}]: {g} vs {e}");
            }
        }
    }
}


fn golden_house() -> Value {
    let fx = fixture();
    let bundle = Bundle::parse(&fx["bundle"].to_string()).unwrap();
    let mut house = House::new(&bundle);
    let mut outs = BTreeMap::new();
    for k in 0..60 {
        outs = house.step(&inputs(&fx, k));
    }
    let mut rooms = serde_json::Map::new();
    for (name, f) in &house.rooms {
        let o = outs[name];
        let comps: Vec<Value> = f.comps.iter().map(|c| serde_json::json!({"mu": c.mu, "x": c.x, "p": c.p})).collect();
        let base = env(&fx["plan_cases"][0]["env"]);
        let envs = [base.clone(), Env { night: !base.night, rad: base.rad + 250.0, wind: base.wind + 4.0, tout: base.tout - 6.0, ..base }];
        let plans: Vec<Value> = envs.iter().map(|e| {
            let p = plan(&f.par, &bundle.shock, &f.comps, house.w[1], e);
            serde_json::json!([p.setpoint, p.energy, p.cold, p.total, p.p_window, p.lam_closed, p.lam_open, p.mass, p.air, p.sensor, p.forecast, p.forecast_phys])
        }).collect();
        rooms.insert(name.clone(), serde_json::json!({"out": [o.m, o.a, o.sensor, o.lam, o.lam_std, o.p_window, o.p_supply], "comps": comps, "plans": plans}));
    }
    serde_json::json!({"w": house.w, "rooms": rooms})
}

#[test]
fn room_model_golden_filter_and_plan_are_frozen() {
    let (mut got, mut exp) = (Vec::new(), Vec::new());
    golden_flat(&golden_house(), &mut got);
    golden_flat(&serde_json::from_str::<Value>(GOLDEN_HOUSE).unwrap(), &mut exp);
    assert_eq!(got.len(), exp.len());
    for (i, (g, e)) in got.iter().zip(&exp).enumerate() {
        assert!((g - e).abs() <= 1e-9, "[{i}]: {g} vs {e}");
    }
}


const GOLDEN: &str = r#"{"h1_l1":{"kal":{"p":[[0.10800000000000004,-0.168,0.428],[0.07191632191761776,-0.04827280660191302,0.07787318806882251],[3.094856932253995,-0.5119425791634751,0.1386806443484959],[0.06185841051058105,-0.03358390083097618,0.06989469814683003],[0.06036847365933351,-0.030093219162836915,0.05910692393539033],[0.06579330103061021,-0.040841618389202236,0.06846064312526057]],"s":[0.3125,0.9606369279999998,123.64552839005766,2.1184064628868056,0.40393221740062524],"v":[0.0,3.522600000000004,190.5824203274148,-174.12449759805074,-52.60117597535686],"x":[[20.4,20.4],[26.01417637111698,6.025234476099586],[81.97958709661427,16.996365137010436],[17.609227896802395,26.462866150604356],[17.455174650038543,35.10262439951873],[25.79653439538677,20.908128187259376]]},"roll":[[20.5,19.5],[18.5,8.149999999999999],[123.8,11.213],[-651.7740000000001,77.00515999999999],[5329.137920000001,-415.57177360000003],[-14606.902139200003,3482.03440484],[138866.18806248004,-12104.374312166401]],"terms":[[-1.0,2.0,0.6,-0.48,0.0,5.209999999999999,0.5],[-5.0,2.0,0.6,-0.6000000000000001,200.0,5.002999999999999,0.62],[-9.0,2.0,0.6,-0.6800000000000002,440.0,10.350000000000001,0.7],[-7.4,2.0,0.6,-0.45999999999999996,352.0,10.915000000000001,0.56],[-2.6,2.0,0.6,-0.6499999999999999,80.0,14.43,0.8200000000000001],[-9.0,2.0,0.6,-0.96,440.0,2.5199999999999996,0.9]]},"h1_l17":{"kal":{"p":[[0.10800000000000004,-0.168,0.428],[0.08265911275473936,-0.06487684471313471,0.09598203347892253],[3.7679428470468683,-0.8597336843212982,0.2628762364979547],[0.07265749047223835,-0.058014185320010014,0.1251163070266088],[0.06773090188606457,-0.04445849820019365,0.08661776947743596],[0.0790352479271259,-0.06315263668111429,0.10223314667047759]],"s":[0.3125,0.8341207479999997,152.49088201455203,2.681010340263729,0.46196901289603437],"v":[0.0,6.189600000000004,-114.59225722111442,-133.28277403029747,-68.31117153746808],"x":[[20.4,20.4],[30.96312336016848,-5.803825968851221],[33.576731261455166,27.629030067893254],[22.676494246534418,14.811206975681237],[11.972438622068523,45.459499300600775],[29.342476590523347,13.957774360428491]]},"roll":[[20.5,19.5],[18.5,-0.42500000000000426],[106.64999999999999,14.589450000000003],[-490.6710999999999,58.25034349999999],[4099.466827,-329.9809526619999],[-11238.575655524,2884.894782258288],[107356.97046423258,-11333.908097105079]],"terms":[[-1.0,2.0,0.6,-0.8300000000000001,0.0,3.459999999999999,0.5],[-5.0,2.0,0.6,-1.0340000000000003,200.0,3.049999999999999,0.62],[-9.0,2.0,0.6,-1.17,440.0,11.33,0.7],[-7.4,2.0,0.6,-0.8519999999999999,352.0,14.051000000000002,0.56],[-2.6,2.0,0.6,-1.2240000000000002,80.0,21.318,0.8200000000000001],[-9.0,2.0,0.6,-1.5899999999999999,440.0,-3.780000000000001,0.9]]},"h300_l1":{"kal":{"p":[[0.10800000000000004,-0.168,0.428],[0.03877366598218008,-0.07130975761663808,0.25380911796319594],[0.006525376836194115,0.006135515741334318,0.18872227044164736],[0.0037908588436017573,0.01121125751398062,0.06653531137514213],[0.0034571137829146033,0.00747091310380474,0.03749465996666321],[0.00450322212188072,0.006302128010588735,0.024004081373824274]],"s":[0.3125,0.047722600888888904,0.05090204462444768,0.03541767339170937,0.032690479605026204],"v":[0.0,0.01855000000000473,-16.412804913922304,-8.124046660748778,-1.6333183421361817],"x":[[20.4,20.4],[20.404739433406313,19.3597884683917],[30.09566779476844,18.215636977609787],[40.32941775609016,-2.2523822912007994],[39.37372865274451,-5.001992348501119],[33.0285379505922,-1.986021248395139]]},"roll":[[20.5,19.5],[20.333333333333336,18.554166666666667],[29.925694444444442,17.513861111111108],[44.57325925925926,17.420705277777774],[45.608761990740746,18.439432431944443],[41.66603879884259,19.38694857208912],[46.84216456182195,18.513715578590027]],"terms":[[0.8333333333333334,0.16666666666666666,0.049999999999999996,0.8766666666666667,0.0,0.4341666666666666,0.5],[0.5,0.16666666666666666,0.049999999999999996,0.8666666666666667,16.666666666666664,0.4169166666666666,0.62],[0.16666666666666674,0.16666666666666666,0.049999999999999996,0.86,36.666666666666664,0.8625,0.7],[0.30000000000000004,0.16666666666666666,0.049999999999999996,0.8783333333333333,29.333333333333332,0.9095833333333334,0.56],[0.7,0.16666666666666666,0.049999999999999996,0.8625,6.666666666666666,1.2025,0.8200000000000001],[0.16666666666666674,0.16666666666666666,0.049999999999999996,0.8366666666666667,36.666666666666664,0.20999999999999996,0.9]]},"h300_l17":{"kal":{"p":[[0.10800000000000004,-0.168,0.428],[0.03838178280822662,-0.06899796007622994,0.2424978699525004],[0.006498504299143344,0.005298905480507864,0.16579045700616193],[0.003746078645331457,0.010397034274957941,0.05903055976098836],[0.003387799112834615,0.006797388764600216,0.03297687474681415],[0.004422152995121142,0.00557236444372375,0.020400063977617858]],"s":[0.3125,0.04667076630555557,0.046085920748886997,0.033711442141681036,0.03133366047106961],"v":[0.0,0.24080000000000368,-15.744850629960322,-8.66199307513628,-2.552357562331512],"x":[[20.4,20.4],[20.466009807744346,18.859011109996416],[30.04284008887157,16.939875883905906],[40.47947756882661,-1.1623554437486447],[39.58543980597337,-3.428469921579687],[33.2642788370016,-0.1740145653349059]]},"roll":[[20.5,19.5],[20.333333333333336,17.839583333333334],[29.806597222222223,16.086607291666667],[44.315534085648146,15.612109000868054],[45.23001172583912,16.589333549349824],[41.09256379964568,17.552777651162277],[46.44089024180133,15.50393133143537]],"terms":[[0.8333333333333334,0.16666666666666666,0.049999999999999996,0.8475,0.0,0.2883333333333332,0.5],[0.5,0.16666666666666666,0.049999999999999996,0.8305,16.666666666666664,0.25416666666666654,0.62],[0.16666666666666674,0.16666666666666666,0.049999999999999996,0.8191666666666667,36.666666666666664,0.9441666666666666,0.7],[0.30000000000000004,0.16666666666666666,0.049999999999999996,0.8456666666666667,29.333333333333332,1.1709166666666668,0.56],[0.7,0.16666666666666666,0.049999999999999996,0.8146666666666667,6.666666666666666,1.7765,0.8200000000000001],[0.16666666666666674,0.16666666666666666,0.049999999999999996,0.7841666666666667,36.666666666666664,-0.31500000000000006,0.9]]},"h60_l1":{"kal":{"p":[[0.10800000000000004,-0.168,0.428],[0.08109415979439594,-0.1534832312760174,0.39453367230080694],[0.057248979637233896,-0.12097219842430752,0.3716260695699841],[0.03366554480596371,-0.08290036613276383,0.29101675109887865],[0.020448773371990876,-0.055550192842617765,0.22442763777811364],[0.014986168338062204,-0.04076197939566483,0.17608764239589564]],"s":[0.3125,0.043199858702222246,0.034602302645405494,0.03242553650228333,0.030814561626809428],"v":[0.0,-0.23628999999999678,-4.180720189654224,-3.9630002739746644,-2.234060768542438],"x":[[20.4,20.4],[20.287411044577357,20.07293459886044],[22.26110109341497,19.823913786669934],[26.787386451627736,14.224416635607682],[29.792041023072997,9.318291411662056],[29.82105779436227,7.188377439212206]]},"roll":[[20.5,19.5],[20.466666666666665,19.310833333333335],[22.397027777777776,19.08392777777778],[26.633654074074073,18.946048077777778],[29.403144106296295,18.93328078195926],[29.60339815265049,18.947147001518346],[32.634403360592685,18.66624084766192]],"terms":[[0.9666666666666667,0.03333333333333333,0.01,0.9753333333333334,0.0,0.08683333333333332,0.5],[0.9,0.03333333333333333,0.01,0.9733333333333334,3.3333333333333335,0.08338333333333332,0.62],[0.8333333333333334,0.03333333333333333,0.01,0.972,7.333333333333333,0.17250000000000001,0.7],[0.86,0.03333333333333333,0.01,0.9756666666666667,5.866666666666666,0.18191666666666667,0.56],[0.94,0.03333333333333333,0.01,0.9725,1.3333333333333333,0.2405,0.8200000000000001],[0.8333333333333334,0.03333333333333333,0.01,0.9673333333333334,7.333333333333333,0.041999999999999996,0.9]]},"h60_l17":{"kal":{"p":[[0.10800000000000004,-0.168,0.428],[0.0808286995735856,-0.15235308959147068,0.3904866358591064],[0.05709726865229288,-0.11921784263913997,0.36235804290085893],[0.03370030159705235,-0.0818675859308708,0.2834405744523359],[0.02059189673461533,-0.055163955122059474,0.21910193258702326],[0.015169842689797729,-0.04058245273475003,0.17129737377409596]],"s":[0.3125,0.043127545318888905,0.034064330637329776,0.03192061302926614,0.03032409750125941],"v":[0.0,-0.19183999999999557,-4.052527722453409,-3.9155402762165465,-2.2588820726203878],"x":[[20.4,20.4],[20.307284471281363,19.949951325693164],[22.274887735009663,19.527554153798313],[26.72137887019423,14.239299929153603],[29.693212523920735,9.582375067183069],[29.720564385663966,7.572198821054956]]},"roll":[[20.5,19.5],[20.466666666666665,19.167916666666667],[22.392263888888888,18.773624291666668],[26.619340717129628,18.50740085200695],[29.376213045131713,18.436515819546297],[29.561524123075348,18.402197763619764],[32.581343361350115,17.840451468054265]],"terms":[[0.9666666666666667,0.03333333333333333,0.01,0.9695,0.0,0.05766666666666665,0.5],[0.9,0.03333333333333333,0.01,0.9661,3.3333333333333335,0.050833333333333314,0.62],[0.8333333333333334,0.03333333333333333,0.01,0.9638333333333333,7.333333333333333,0.18883333333333333,0.7],[0.86,0.03333333333333333,0.01,0.9691333333333333,5.866666666666666,0.23418333333333335,0.56],[0.94,0.03333333333333333,0.01,0.9629333333333333,1.3333333333333333,0.3553,0.8200000000000001],[0.8333333333333334,0.03333333333333333,0.01,0.9568333333333333,7.333333333333333,-0.06300000000000001,0.9]]}}"#;

const GOLDEN_HOUSE: &str = r#"{"rooms":{"kueche":{"comps":[{"mu":0.011964387143470884,"p":[0.07298359241903321,0.004292880843154303,0.007456555934292833,0.004292880843154303,0.0036091892991369544,-0.0011579538759685726,0.007456555934292833,-0.0011579538759685726,0.00974527997118609],"x":[21.556187791632475,20.635189617931168,1.0634456868887856]},{"mu":0.0002885020365736443,"p":[0.08530250449660425,0.0007024425673688182,0.03020102408915241,0.0007024425673688182,0.005034742823099644,-0.015245076356051889,0.03020102408915241,-0.015245076356051889,0.2931486438163508],"x":[21.73277285815429,20.58134828860727,1.5226410841906548]},{"mu":0.9644967139000007,"p":[0.07298041625439977,0.0042932677218912,0.007453350876208188,0.0042932677218912,0.0036091342454369285,-0.0011575187781977148,0.007453350876208188,-0.0011575187781977148,0.009741679570852228],"x":[21.556223359460585,20.635187550278417,1.0634739579895354]},{"mu":0.023250396919954675,"p":[0.08530050960347843,0.0007025864094570385,0.030199988381820905,0.0007025864094570385,0.0050346921440797,-0.015244661012953645,0.030199988381820905,-0.015244661012953645,0.2931427334774294],"x":[21.7328110597792,20.5813489368662,1.5226565903056228]}],"out":[21.560379602926837,20.63392027314852,20.911858072082012,1.0742822688542761,0.1458046482352387,0.0044485132715329214,0.9877471108199555],"plans":[[21.0,12.311920982170422,8.024353476192509,20.33627445836293,0.0044485132715329214,1.0722787579351845,3.0,21.560379602926837,20.63392027314852,20.911858072082012,20.816455081763827,20.816455081763827],[21.5,24.342524274614178,20.40917404318293,59.7516983177971,0.0044485132715329214,1.0722787579351845,3.0,21.560379602926837,20.63392027314852,20.911858072082012,20.234511788682124,20.234511788682124]]},"schlafzimmer":{"comps":[{"mu":0.012208816846942711,"p":[0.8966964839707462,0.2543198698956216,0.0047759867383144585,0.2543198698956216,0.09231513037577777,-0.002380932329081883,0.0047759867383144585,-0.002380932329081883,0.005339928417260262],"x":[27.423039504623194,24.16365558473867,0.9600082902970193]},{"mu":0.000044072333101818725,"p":[0.8986314206920216,0.2558151285424746,0.0016985039319250136,0.2558151285424746,0.09964682158213767,-0.02126762567293224,0.0016985039319250136,-0.02126762567293224,0.19058618204518132],"x":[27.424725561981457,24.182924804766134,0.8775389221520035]},{"mu":0.984193021586057,"p":[0.08127605075860804,0.025231876642119087,0.0004481060890298764,0.025231876642119087,0.025523728421639424,-0.0038017735905698713,0.0004481060890298764,-0.0038017735905698713,0.005306560806573619],"x":[28.749147602957283,24.404781523062177,0.9630721731954432]},{"mu":0.0035540892338984695,"p":[0.08134501103617901,0.025924635912380225,-0.0006970255975157082,0.025924635912380225,0.03262924572992399,-0.022234309843088048,-0.0006970255975157082,-0.022234309843088048,0.19059786670945503],"x":[28.750749717710903,24.42420651613931,0.8792426341026051]}],"out":[28.732904715754916,24.401896921059713,24.401896921059713,0.9627330594979921,0.07745304218855892,0.000018444557427035664,0.9877471108199555],"plans":[[7.0,0.0,0.0,0.0,0.000018444557427035664,0.9627345998509073,3.0,28.732904715754916,24.401896921059713,24.401896921059713,24.313680924213177,24.313680924213177],[20.5,38.820220754163486,0.7325603469769689,39.552781101140454,0.000018444557427035664,0.9627345998509073,3.0,28.732904715754916,24.401896921059713,24.401896921059713,23.021185713796136,23.021185713796136]]},"wohnzimmer":{"comps":[{"mu":0.012061028444684424,"p":[0.0949352820313466,-0.006095567274857294,0.023162378323455204,-0.006095567274857294,0.02240674691902409,-0.017964701759393898,0.023162378323455204,-0.017964701759393898,0.031700806931278205],"x":[23.792975111899374,21.862162392103716,0.9247857200631462]},{"mu":0.00019186073536010467,"p":[0.16411672545409625,-0.060391296277100395,0.12281130407178148,-0.060391296277100395,0.06839916954844115,-0.13980360859379143,0.12281130407178148,-0.13980360859379143,0.6098172046284831],"x":[23.573291727976276,22.013664464432523,0.5789253728683507]},{"mu":0.974725119821015,"p":[0.09363207989290914,-0.0048892363219178,0.019329488459560732,-0.0048892363219178,0.02230709745218547,-0.016151834707258002,0.019329488459560732,-0.016151834707258002,0.028671636419123375],"x":[23.908801031374782,21.841262412781955,0.9485510783300004]},{"mu":0.013021990998940497,"p":[0.12080173091508797,-0.036802949264947704,0.08661023065506651,-0.036802949264947704,0.055871357594262205,-0.11849341906262935,0.08661023065506651,-0.11849341906262935,0.5733506978736969],"x":[23.791160822101887,21.93086706106085,0.7310887425032644]}],"out":[23.90580777085742,21.842714396134802,22.461642408551587,0.9453617344285435,0.19118351679135864,0.0006171888833068239,0.9877471108199555],"plans":[[20.5,12.840315603502575,0.3362526150799359,13.176568218582512,0.0006171888833068239,0.9454950677565382,3.0,23.90580777085742,21.842714396134802,22.461642408551587,22.328696662285342,22.328696662285342],[21.0,25.14598419981923,1.5792488100568274,26.72523300987606,0.0006171888833068239,0.9454950677565382,3.0,23.90580777085742,21.842714396134802,22.461642408551587,21.508149506506708,21.508149506506708]]}},"w":[0.012252889180044529,0.9877471108199555]}"#;
