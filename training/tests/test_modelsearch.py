import copy
import json
from datetime import datetime, timedelta, timezone
import numpy as np
import pandas as pd
import pyarrow as pa
import pyarrow.ipc as ipc
import pytest
from heattrain import modelsearch as MS

START = datetime(2000, 1, 3, tzinfo=timezone.utc)
DAYS = 10


def write(raw, name, table):
    d = raw / name
    d.mkdir(parents=True, exist_ok=True)
    with ipc.new_file(str(d / "a.1.arrows"), table.schema) as w:
        w.write_table(table)


def room_series(offset):
    n = DAYS * 288
    ts = [START + timedelta(minutes=5 * i) for i in range(n)]
    temp, demand, sp = [], [], []
    t = 19.0 + offset
    for x in ts:
        hour = (x + timedelta(hours=1)).hour
        s = 21.0 if 6 <= hour < 22 else 16.0
        dem = float(np.clip((s - t) * 0.6, 0, 1) * 100) if s > t else 0.0
        t += (6.0 * dem / 100 - (t - 5.0) / 20.0) * (5 / 60)
        temp.append(t)
        demand.append(dem)
        sp.append(s)
    return ts, temp, demand, sp


@pytest.fixture(scope="module")
def cfg(tmp_path_factory):
    base = tmp_path_factory.mktemp("lake")
    raw, out = base / "raw", base / "out"
    rows = {"ts": [], "node": [], "cluster": [], "attribute": [], "v_i64": [], "v_f64": [], "source": []}
    for node, off in ((1, 0.0), (2, 0.7)):
        ts, temp, demand, sp = room_series(off)
        for attr, vals in ((0, [round(v * 2) * 50 for v in temp]), (8, [round(v) for v in demand]), (18, [round(v * 100) for v in sp])):
            rows["ts"] += ts
            rows["node"] += [node] * len(ts)
            rows["cluster"] += [513] * len(ts)
            rows["attribute"] += [attr] * len(ts)
            rows["v_i64"] += vals
            rows["v_f64"] += [None] * len(ts)
            rows["source"] += ["x"] * len(ts)
    schema = pa.schema([("ts", pa.timestamp("us", "UTC")), ("node", pa.int64()), ("cluster", pa.int64()), ("attribute", pa.int64()), ("v_i64", pa.int64()), ("v_f64", pa.float64()), ("source", pa.string())])
    write(raw, "attribute_reports", pa.table(rows, schema=schema))
    hours = [START - timedelta(hours=2) + timedelta(hours=i) for i in range(DAYS * 24 + 6)]
    write(raw, "weather", pa.table({"ts": pa.array(hours, pa.timestamp("us", "UTC")), "kind": ["forecast"] * len(hours), "issued_ts": pa.array(hours, pa.timestamp("us", "UTC")),
                                    "fetched_ts": pa.array(hours, pa.timestamp("us", "UTC")), "temp_c": [5.0] * len(hours), "wind_ms": [2.0] * len(hours), "radiation_wm2": [0.0] * len(hours), "cloud_pct": [50.0] * len(hours)}))
    since = START + timedelta(days=2)
    ev = [(since + timedelta(hours=1), "supply", 1, json.dumps({"state": "start", "since_ms": int(since.timestamp() * 1000)})),
          (since + timedelta(hours=4), "supply", 1, json.dumps({"state": "end"}))]
    write(raw, "events", pa.table({"ts": pa.array([e[0] for e in ev], pa.timestamp("us", "UTC")), "kind": [e[1] for e in ev], "node": [e[2] for e in ev], "detail": [e[3] for e in ev]}))
    c = copy.deepcopy(MS.CONFIG)
    c["raw"], c["out"] = str(raw), str(out)
    c["frame"].update({"rooms": {1: "alpha", 2: "beta"}, "frozen": {}, "air_room": "none"})
    c["ladder"].update({"folds": 2, "horizons_h": [1, 6], "max_nfev": 3, "kalman_nfev": 3, "workers": 1, "fit_stride_h": 12, "fit_sample_min": 60, "criterion": {"h_short": 1, "h_long": 6, "rooms_min": 1, "rmse_max": 1.0}})
    c["heatup"]["special_day"] = None
    return c


@pytest.fixture(scope="module")
def frame(cfg):
    return MS.Frame(cfg).save(cfg["out"])


def test_frame(frame, cfg):
    assert set(frame.room.astype(str)) == {"alpha", "beta"}
    a = frame[frame.room == "alpha"]
    assert a.supply_off.any() and not frame[frame.room == "beta"].supply_off.any()
    assert a.supply_house.any() and not a.fault_frozen.any()
    assert a.temp.notna().mean() > 0.99 and a.tout.notna().all()


def test_ladder(frame, cfg):
    res = MS.Ladder(cfg, frame).summarize()
    e = pd.read_parquet(f"{cfg['out']}/ladder/errors.parquet")
    assert {"persistence", "ridge", "ridge_noor", "1r1c", "2r2c", "1r1c_hold", "2r2c_hold", "kalman_rc2"} <= set(e.model)
    t = res["rmse_all"]
    assert np.isfinite(t.to_numpy()).all()
    assert (t.xs("ridge", level="model")[6] < t.xs("persistence", level="model")[6] * 1.5).all()
    assert set(res["all"]) == {"oracle", "no_oracle"}
    assert "best_per_room" in res["all"]["oracle"]


def test_cooldown(frame, cfg):
    sm = MS.Cooldown(cfg, frame).run()
    g = sm[(sm.variant == "tout") & (sm.room == "alpha")]
    assert len(g) == 1 and 10 < g["median"].iloc[0] < 40
    assert (sm.variant == "tout_zero_strict").any()


def test_heatup(frame, cfg):
    h = MS.Heatup(cfg, frame).run()
    rep = h.report()
    assert (h.res.status == "hit").all() and len(h.res) >= 6
    assert rep["metrics"]["const_ramp"]["all"]["n_pred"] > 0
    assert set(rep["criterion"]) == {"model", "model_closed", "median_baseline", "fixed_baseline"}
    assert rep["survival"]["all"]["hit"] == len(h.res)
    assert MS.kaplan_meier([10, 20, 30], [True, True, False], 25) == pytest.approx(1 / 3)
