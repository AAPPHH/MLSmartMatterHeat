import copy
import json
import os
from pathlib import Path
import numpy as np
import pytest
from heattrain.__main__ import CONFIG
from heattrain.thermal import DEMAND, DEV_TEMP, SETPOINT, TEMP, RoomData, RoomMap, ThermalModel, build_rooms, fit_room, night_mask, thermal

CFG = copy.deepcopy(CONFIG["thermal"])
TRUE = {"a1": 8.0, "a2": 2.0, "b1": 0.6, "b2": 0.5, "b3": 0.04, "b4": 0.3, "w": 0.7, "ts": 55.0, "ts_night": 55.0}
T0 = 1_790_000_000.0
LAKE = Path(os.environ.get("HEAT_LAKE_TODAY", "data/lake_today"))


def simulate(hours=72, seed=0, report_p=0.25, invalid=0.03, noise=0.03):
    rng = np.random.default_rng(seed)
    n = hours * 60
    t = np.arange(n) * 60.0
    u = np.zeros(n)
    k = 0
    while k < n:
        L = int(rng.integers(30, 120))
        u[k:k + L] = rng.choice([0.0, 0.2, 0.5, 1.0])
        k += L
    tout = 8 + 5 * np.sin(2 * np.pi * (t / 86400 - 0.6)) + np.cumsum(rng.normal(0, 0.02, n))
    wind = np.clip(3 + np.cumsum(rng.normal(0, 0.1, n)) * 0.3, 0, 12)
    rad = np.clip(300 * np.sin(2 * np.pi * (t / 86400 - 0.25)), 0, None) * (0.6 + 0.4 * np.sin(t / 20000) ** 2)
    sub = 10
    h = 1 / 60 / sub
    tr, ta = 20.0, 19.0
    air, sens = np.zeros(n), np.zeros(n)
    p = TRUE
    for i in range(n):
        for _ in range(sub):
            dr = p["a1"] * u[i] * (p["ts"] - tr) - p["a2"] * (tr - ta)
            da = p["b1"] * (tr - ta) - (p["b2"] + p["b3"] * wind[i]) * (ta - tout[i]) + p["b4"] * rad[i] / 100
            tr += h * dr + rng.normal(0, 0.02) * np.sqrt(h * 60)
            ta += h * da + rng.normal(0, 0.005) * np.sqrt(h * 60)
        air[i], sens[i] = ta, p["w"] * tr + (1 - p["w"]) * ta
    y = np.full(n, np.nan)
    rep = rng.random(n) < report_p
    rep[0] = True
    y[rep] = np.round(sens[rep] + rng.normal(0, noise, rep.sum()), 2)
    d = RoomData("synth", 1, T0, 60.0, y, np.interp(t, t[rep], y[rep]), u, np.full(n, np.nan), tout, wind, rad, np.zeros(n, bool), {}, {"n_invalid_demand": int(invalid * n), "start": T0, "end": T0 + t[-1]})
    return d, air, sens


@pytest.fixture(scope="module")
def synth():
    return simulate()


@pytest.fixture(scope="module")
def doc(synth):
    return fit_room(synth[0], CFG)


def test_recovers_parameters(doc):
    p = doc["params"]
    assert doc["structure"] == "rc2"
    assert abs(p["w"] - TRUE["w"]) < 0.2
    assert 0.5 < p["b2"] / TRUE["b2"] < 2.0
    assert abs(p["ts"] - TRUE["ts"]) < 15
    tau = doc["tau_min"]
    assert tau[0] < tau[1]
    assert doc["metrics"]["rc2"]["rmse_horizon"] < doc["metrics"]["rc2"]["rmse_persistence"]


def test_virtual_thermometer_tracks_air(synth, doc):
    d, air, sens = synth
    est = ThermalModel(doc, CFG).estimate(d)
    sensor_err = np.sqrt(np.mean((sens - air) ** 2))
    model_err = np.sqrt(np.mean((est["air"][200:] - air[200:]) ** 2))
    assert model_err < 0.3 * sensor_err
    assert model_err < 2.5
    assert est["air_total_std"][200:].mean() > est["air_std"][200:].mean()


def test_predict_and_lead_time(synth, doc):
    d, air, _ = synth
    m = ThermalModel(doc, CFG)
    est = m.estimate(d)
    x0 = (est["radiator"][-1], est["air"][-1])
    tr = m.predict(x0, 120, 8.0, u=1.0)
    assert tr[-1, 1] > tr[0, 1]
    lt = m.lead_time((19.0, 19.0), 21.0, 8.0)
    assert lt is not None and 5 < lt < 240


def test_sparse_reports_and_invalid_demand():
    d, air, _ = simulate(hours=48, seed=3, report_p=0.04, invalid=0.1)
    doc = fit_room(d, CFG)
    assert np.isfinite(doc["params"]["w"])
    assert doc["structure"] in ("rc1", "rc2")
    assert any("invalid demand" in w for w in doc["warnings"])


def test_night_mask():
    m = night_mask(np.array([1_790_000_000.0 + 3600 * i for i in range(24)]), CFG)
    assert 4 <= m.sum() <= 9


def test_invalid_134_treated_as_missing():
    reports = [(T0 + 60 * i, 5, 0, 2000.0 + i) for i in range(400)]
    reports += [(T0 + 60 * i, 5, 8, 134.0 if i % 7 == 0 else 40.0) for i in range(400)]
    weather = [(T0 + 3600 * i, "obs", None, 8.0, 2.0, 0.0) for i in range(10)]
    rooms, skipped = build_rooms(reports, weather, [], CFG)
    assert not skipped
    assert rooms[0].info["n_invalid_demand"] > 0
    assert rooms[0].u.max() <= 1.0 and rooms[0].u.min() >= 0.0


@pytest.mark.skipif(not LAKE.is_dir(), reason="lake_today files absent")
def test_real_data_smoke(tmp_path):
    docs, out = thermal({"thermal": CFG}, LAKE, tmp_path)
    assert docs
    for d in docs:
        j = json.loads((out / f"{d['room']}.json").read_text())
        assert j["params"] and j["span"] and "warnings" in j and "bounds" in j


REMAPS = [T0 + 2 * 86400, T0 + 4 * 86400]
MAPS = [{"A": [1], "B": [2]}, {"A": [2], "B": [1]}, {"A": [3], "B": [1]}]


def remap_meta():
    rooms = [("rooms", json.dumps([{"name": r, "nodes": n} for r, n in m.items()]), t) for m, t in zip(MAPS, [T0 - 86400] + REMAPS)]
    return rooms + [("devices", json.dumps([{"node": 12, "kind": "air", "room": r}]), t) for r, t in (("A", T0 - 86400), ("B", REMAPS[0]))]


def remap_lake(days=6):
    t = T0 + np.arange(0, days * 86400, 300.0)
    reports = [(x, n, a, v) for n in (1, 2, 3) for a, v in ((TEMP, 1000.0 + 100 * n), (DEMAND, 10.0 * n), (SETPOINT, 2000.0)) for x in t]
    weather = [(x, "obs", x, 5.0, 2.0, 0.0) for x in T0 + np.arange(-3600, days * 86400 + 3600, 3600.0)]
    return reports, weather, [(x, 12, DEV_TEMP, 2000.0) for x in t]


def grid_of(d):
    tt = d.t0 + np.arange(d.n) * d.dt
    pad = np.zeros(d.n, bool)
    for s in REMAPS:
        pad |= (tt >= s - 1800) & (tt <= s + 10800)
    return tt, np.searchsorted(REMAPS, tt, side="right"), pad


def test_room_map_is_time_aware_and_vectorised():
    rm = RoomMap.from_meta(remap_meta())
    t = np.array([T0, REMAPS[0] + 1, REMAPS[1] + 1])
    assert rm.swaps == REMAPS and rm.current() == MAPS[-1] and rm.node("A") == 3
    assert list(rm.room_of(1, t)) == ["A", "B", "B"] and list(rm.room_of(3, t)) == [None, None, "A"]
    assert rm.nodes_of("B", T0) == [2] and list(rm.node_at("A", t)) == [1, 2, 3]
    assert list(rm.device_room(12, t)) == ["A", "B", "B"] and rm.devices()[0]["room"] == "B"
    assert not rm.keep(REMAPS[0] - 1700) and not rm.keep(REMAPS[0] + 10700) and rm.keep(REMAPS[0] + 11000) and rm.keep(REMAPS[0] - 1900)


def test_room_series_follow_the_node_of_each_period_and_drop_the_remap_pad():
    reports, weather, dev = remap_lake()
    rooms, _ = build_rooms(reports, weather, remap_meta(), CFG, devices=dev)
    d = {x.room: x for x in rooms}
    assert set(d) == {"A", "B"}
    for room, nodes in (("A", [1, 2, 3]), ("B", [2, 1, 1])):
        x = d[room]
        tt, per, pad = grid_of(x)
        for p, n in enumerate(nodes):
            m = (per == p) & ~pad
            assert np.nanmin(x.y[m]) == np.nanmax(x.y[m]) == 10.0 + n
            assert np.median(x.u[m]) == pytest.approx(0.1 * n)
        assert np.isnan(x.y[pad]).all() and x.bad[pad].all()
    air = lambda room: np.isfinite(d[room].ext["ya"][0]) if d[room].ext["ya"] else np.zeros(d[room].n, bool)
    assert air("A")[grid_of(d["A"])[0] < REMAPS[0]].any() and not air("A")[grid_of(d["A"])[0] >= REMAPS[0]].any()
    assert not air("B")[grid_of(d["B"])[0] < REMAPS[0]].any() and air("B")[grid_of(d["B"])[0] >= REMAPS[0]].any()


def test_room_data_carries_the_current_node_and_neighbours():
    reports, weather, _ = remap_lake(days=5)
    meta = remap_meta() + [("links", json.dumps([{"a": "A", "b": "B", "kind": "wall"}]), T0)]
    d = {x.room: x for x in build_rooms(reports, weather, meta, CFG)[0]}
    assert d["A"].node == 3 and d["B"].node == 1
    assert d["A"].info["neighbour_nodes"] == {"wall": [1]} and d["B"].info["neighbour_nodes"] == {"wall": [3]}


def test_lake_without_room_meta_falls_back_to_the_config_mapping():
    reports, weather, _ = remap_lake(days=1)
    d = {x.room: x for x in build_rooms(reports, weather, [], dict(CFG, nodes={"A": 1, "B": 2}))[0]}
    assert set(d) == {"A", "B", "node3"} and d["A"].node == 1 and np.nanmax(d["A"].y) == np.nanmin(d["A"].y) == 11.0 and not d["A"].bad[1:-1].any()
    assert {x.room for x in build_rooms(reports, weather, [], CFG)[0]} == {"node1", "node2", "node3"}
