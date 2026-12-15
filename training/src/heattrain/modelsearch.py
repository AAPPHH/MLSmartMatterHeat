import copy
import glob
import json
import os
import time
from pathlib import Path
from concurrent.futures import ProcessPoolExecutor
import numpy as np
import pandas as pd
import pyarrow as pa
import pyarrow.ipc as ipc
from scipy.optimize import least_squares
from sklearn.linear_model import RidgeCV
from sklearn.preprocessing import StandardScaler
from heattrain import thermal as TH
from heattrain.__main__ import CONFIG as TRAIN_CFG

ROOT = Path(__file__).resolve().parents[3]
CONFIG = {
    "raw": str(ROOT / "data/offline/raw"),
    "out": str(ROOT / "data/offline/modelsearch"),
    "tz": "Europe/Berlin",
    "steps": ["frame", "ladder", "cooldown", "heatup"],
    "frame": {
        "nodes": None, "remap": {"pre_min": 30, "pad_min": 180}, "step": "5min", "stale_min": 30,
        "frozen": {5: ("2026-12-01 19:14", "2026-12-02 20:30")}, "frost_sp": 800, "demand_max": 100,
        "air_node": 12, "air": {1037: "co2", 1029: "rh", 1026: "air_temp"},
        "min_clean_h": 20, "weather_obs": ("obs", "observed", "observation"),
    },
    "ladder": {
        "dt_min": 5, "horizons_h": [1, 6, 12, 24], "folds": 5, "temp_valid": (5.0, 40.0), "eval_stride_h": 1, "fit_stride_h": 4,
        "fit_sample_min": 30, "ridge_stride_min": 30, "ridge_lags_min": [10, 20, 30, 45, 60], "ridge_alphas": [0.1, 1, 10, 100, 1000],
        "night_hours": (22, 5), "max_nfev": 40, "kalman_nfev": 60, "workers": 5, "tie_tol": 0.01, "bound_tol": 1e-3,
        "kalman_bounds": {"a1": (0.05, 10.0), "a2": (0.05, 10.0), "b1": (0.02, 10.0)},
        "criterion": {"h_short": 6, "h_long": 24, "rooms_min": 3, "rmse_max": 1.0},
        "verdicts": {
            "oracle": {"grey": ["1r1c", "2r2c", "kalman_rc2"], "rivals": ["persistence", "ridge"]},
            "no_oracle": {"grey": ["1r1c_hold", "2r2c_hold"], "rivals": ["persistence", "ridge_noor"]},
        },
        "grey": {
            "1r1c": {"names": ["a1", "b2", "b3", "b4", "ts", "c"], "x0": [3, 0.1, 0.02, 0.02, 45, 0.3], "lo": [0, 0.001, 0, 0, 22, -3], "hi": [15, 2, 0.5, 0.5, 75, 3], "sub": 1},
            "2r2c": {"names": ["a1", "a2", "b1", "b2", "b3", "b4", "w", "ts", "c", "d0"], "x0": [3, 2, 1, 0.1, 0.02, 0.02, 0.7, 45, 0.3, 0.5],
                     "lo": [0, 0.05, 0.05, 0.001, 0, 0, 0.2, 22, -3, 0], "hi": [15, 10, 10, 2, 0.5, 0.5, 0.99, 75, 3, 5], "sub": 2},
        },
    },
    "cooldown": {
        "night": (22, 6), "min_h": {"supply": 2.0, "zero": 3.0}, "temp_min": 5.0, "dt_h": 5 / 60, "tau_bounds": (1.0, 2000.0),
        "tau_starts": (10.0, 40.0, 150.0), "cv_max": 0.30, "rmse_max": 0.2, "min_stretches": 3, "interior": (1.5, 1900.0),
        "variants": {
            "tout": {"ws": [1.0], "kinds": ["supply", "zero"], "min_drop": 0.5},
            "neighbour_mix": {"ws": [0.0, 0.25, 0.5, 0.75, 1.0], "kinds": ["supply", "zero"], "min_drop": 0.5},
            "tout_zero_strict": {"ws": [1.0], "kinds": ["zero"], "min_drop": 1.5},
        },
    },
    "heatup": {
        "min_rise": 0.99, "min_prev_sp": 10.0, "min_gap": 0.5, "hit_tol": 0.3, "max_steps": 96, "dt_h": 5 / 60, "lag": 3, "margin": 24,
        "tol_min": 15, "crit_within": 0.8, "crit_med": 10.0, "fixed_min": 25, "km_min": 45, "preheat_rise": 2.0, "preheat_tout": 0.0,
        "special_day": None, "scopes": ("all", "ramp"), "lead_gap": (1.5, 2.6), "supply_col": "supply_house",
    },
}


def jdump(obj, path):
    json.dump(obj, open(path, "w"), indent=1, default=lambda x: x.item() if hasattr(x, "item") else str(x))


class Lake:
    def __init__(self, raw):
        self.raw = raw

    def table(self, name, columns=None):
        parts = []
        for f in sorted(glob.glob(f"{self.raw}/{name}/*.arrows")):
            try:
                t = ipc.open_file(f).read_all()
            except Exception:
                t = ipc.open_stream(f).read_all()
            parts.append(t.select(columns) if columns else t)
        if not parts:
            return pd.DataFrame(columns=columns or [])
        return pa.concat_tables(parts).to_pandas()


class Frame:
    def __init__(self, cfg=CONFIG):
        self.cfg, self.c = cfg, cfg["frame"]
        self.lake = Lake(cfg["raw"])
        m = self.lake.table("meta")
        self.rm = TH.RoomMap.from_meta([(k, v, t.timestamp()) for k, v, t in zip(m.key.astype(str), m.value, m.valid_from)] if len(m) else [], self.c["nodes"], self.c)

    def reports(self):
        r = self.lake.table("attribute_reports", ["ts", "node", "cluster", "attribute", "v_i64", "v_f64"])
        r = r[(r.cluster == 513)].copy()
        r["v"] = r.v_i64.astype(float).where(r.v_i64.notna(), r.v_f64)
        return r.drop_duplicates(["ts", "node", "attribute", "v"]).sort_values("ts")

    def weather(self):
        w = self.lake.table("weather")
        w["obs"] = w.kind.astype(str).isin(self.c["weather_obs"])
        w = w.sort_values(["ts", "obs", "fetched_ts"]).drop_duplicates("ts", keep="last").set_index("ts")
        return w[["temp_c", "wind_ms", "radiation_wm2"]].rename(columns={"temp_c": "tout", "wind_ms": "wind", "radiation_wm2": "rad"})

    def events(self):
        e = self.lake.table("events", ["ts", "kind", "node", "detail"])
        return e[e.kind.astype(str).isin(["supply", "window_open", "window_close"])].copy()

    def air(self):
        d = self.lake.table("device_readings", ["ts", "node", "cluster", "name", "value"])
        d = d[(d.node == self.c["air_node"]) & d.cluster.isin(self.c["air"]) & (d.name.astype(str) == "MeasuredValue")]
        out = {}
        for c, n in self.c["air"].items():
            s = d[d.cluster == c].drop_duplicates("ts").set_index("ts").value.sort_index().astype(float)
            out[n] = s if n == "co2" else s / 100.0
        return out

    def spans(self, ev, node, kind_on, kind_off):
        e = ev[ev.node == node].sort_values("ts")
        res, start = [], None
        for ts, k, d in zip(e.ts, e.kind.astype(str), e.detail):
            if kind_on == "supply":
                if k != "supply":
                    continue
                dj = json.loads(d) if d else {}
                if dj.get("state") == "start":
                    if start is None:
                        start = pd.Timestamp(dj["since_ms"], unit="ms", tz="UTC")
                elif start is not None:
                    res.append((start, ts))
                    start = None
            elif k == kind_on and start is None:
                start = ts
            elif k == kind_off and start is not None:
                res.append((start, ts))
                start = None
        if start is not None:
            res.append((start, None))
        return res

    def mark(self, idx, spans, end):
        m = np.zeros(len(idx), bool)
        for a, b in spans:
            m |= (idx >= a.floor(self.c["step"])) & (idx <= (b if b is not None else end))
        return m

    def build(self):
        c = self.c
        r, w, ev, air = self.reports(), self.weather(), self.events(), self.air()
        t0, t1 = r.ts.min().ceil(c["step"]), r.ts.max().floor(c["step"])
        idx = pd.date_range(t0, t1, freq=c["step"], tz="UTC")
        wg = w.reindex(w.index.union(idx)).interpolate("time", limit=24).reindex(idx)
        frames, sec = [], idx.as_unit("ns").asi8 / 1e9
        keep, air_room = self.rm.keep(sec), self.rm.device_room(c["air_node"], sec)
        nf = {}
        for tr in self.rm.tracks(sorted(r[r.attribute == 0].node.unique().tolist())):
            parts = [nf.setdefault(n, self.node_frame(r, wg, ev, idx, t1, n))[(sec >= a) & (sec < b)] for a, b, n in tr.pieces]
            f = pd.concat(parts).reindex(idx)
            for k in ("window_open", "supply_off", "fault_frozen", "fault_demand", "fault_stale"):
                f[k] = f[k].fillna(False).astype(bool)
            f["fault"] = f.fault.fillna(True).astype(bool) | ~keep
            for n in ("co2", "rh", "air_temp"):
                f[n] = np.nan
            here = air_room == tr.room
            for n, s in air.items():
                s = s[~s.index.duplicated()]
                f.loc[here, n] = s.reindex(s.index.union(idx)).ffill(limit=12).reindex(idx)[here]
            f["room"] = tr.name
            f.index.name = "ts"
            frames.append(f.reset_index())
        df = pd.concat(frames, ignore_index=True)
        df["supply_house"] = df.groupby("ts").supply_off.transform("max")
        df["room"] = df.room.astype("category")
        return df

    def node_frame(self, r, wg, ev, idx, t1, node):
        c = self.c
        f, age = pd.DataFrame(index=idx), pd.DataFrame(index=idx)
        for a, name in ((0, "temp"), (8, "demand"), (18, "setpoint")):
            s = r[(r.node == node) & (r.attribute == a)].drop_duplicates("ts", keep="last").set_index("ts").v
            s = s / 100.0 if a != 8 else s
            f[name] = s.reindex(s.index.union(idx)).ffill().reindex(idx)
            last = pd.Series(s.index, index=s.index).reindex(s.index.union(idx)).ffill().reindex(idx)
            age[name] = (idx.to_series() - last).dt.total_seconds() / 60
        f = f.join(wg)
        frost = f.setpoint.round(2) == c["frost_sp"] / 100.0
        f["window_open"] = self.mark(idx, self.spans(ev, node, "window_open", "window_close"), t1) | frost.values
        f["supply_off"] = self.mark(idx, self.spans(ev, node, "supply", None), t1)
        bad_demand = f.demand > c["demand_max"]
        stale = (age.temp > c["stale_min"]) | f.temp.isna()
        fz = np.zeros(len(idx), bool)
        if node in c["frozen"]:
            a, b = (pd.Timestamp(x, tz=self.cfg["tz"]).tz_convert("UTC") for x in c["frozen"][node])
            fz = (idx >= a) & (idx <= b)
        f["fault"] = bad_demand.values | stale.values | fz
        f["fault_frozen"], f["fault_demand"], f["fault_stale"] = fz, bad_demand.values, stale.values
        f["demand"] = f.demand.where(~bad_demand)
        return f

    def clean_days(self, df):
        df = df.copy()
        df["day"] = df.ts.dt.tz_convert(self.cfg["tz"]).dt.strftime("%Y-%m-%d")
        need = self.c["min_clean_h"] * 12
        out = {}
        for room, g in df.groupby("room", observed=True):
            ok = g.groupby("day")[["fault", "window_open", "temp"]].apply(lambda x: (~x.fault & ~x.window_open & x.temp.notna()).sum() >= need and len(x) >= 280)
            out[room] = sorted(ok[ok].index)
        return out

    def save(self, out):
        os.makedirs(out, exist_ok=True)
        df = self.build()
        df.to_parquet(f"{out}/frame.parquet", index=False)
        jdump(self.clean_days(df), f"{out}/days.json")
        return df


class RoomSeries:
    def __init__(self, df, cfg, tz):
        self.cfg = cfg
        df = df.sort_values("ts").reset_index(drop=True)
        lo, hi = cfg["temp_valid"]
        t = df.temp.where((df.temp >= lo) & (df.temp <= hi))
        self.temp_raw = t.to_numpy(float)
        self.ok = (t.notna() & ~df.fault_stale).to_numpy()
        self.y = np.where(self.ok, self.temp_raw, np.nan)
        self.u = (df.demand.ffill().fillna(0.0) / 100.0).to_numpy(float)
        self.sp = df.setpoint.ffill().bfill().to_numpy(float)
        self.tout, self.wind, self.rad = (df[k].to_numpy(float) for k in ("tout", "wind", "rad"))
        self.bad_in = (df.fault_frozen | df.fault_demand).to_numpy(bool)
        self.win = df.window_open.to_numpy(bool)
        loc = df.ts.dt.tz_convert(tz)
        self.day = loc.dt.normalize().dt.tz_localize(None)
        a, b = cfg["night_hours"]
        h = loc.dt.hour.to_numpy()
        self.night = (h >= a) | (h < b)
        self.n = len(df)
        self.cbad = np.concatenate([[0], np.cumsum(self.bad_in)])
        self.cwin = np.concatenate([[0], np.cumsum(self.win)])
        self.cu = np.concatenate([[0], np.cumsum(self.u)])
        days = sorted(self.day[self.ok].unique())
        blocks = {d: min(i * cfg["folds"] // len(days), cfg["folds"] - 1) for i, d in enumerate(days)}
        self.block = np.array([blocks.get(d, -1) for d in self.day])
        self.cblock = {}

    def pair_valid(self, j, H, nowin):
        e = j + H
        inb = e < self.n
        e = np.where(inb, e, 0)
        v = inb & self.ok[j] & self.ok[e] & ((self.cbad[e + 1] - self.cbad[j]) == 0)
        if nowin:
            v &= (self.cwin[e + 1] - self.cwin[j]) == 0
        return v

    def origins(self, blocks, stride, horizon, exclude=None):
        j = np.arange(0, self.n, stride)
        j = j[np.isin(self.block[j], blocks) & self.ok[j]]
        if exclude is not None:
            if exclude not in self.cblock:
                self.cblock[exclude] = np.concatenate([[0], np.cumsum(self.block == exclude)])
            cb = self.cblock[exclude]
            end = np.minimum(j + horizon, self.n - 1)
            j = j[(cb[end + 1] - cb[j]) == 0]
        return j

    def recent_valve(self, j, L=12):
        k = np.maximum(j - L, 0)
        return (self.cu[j + 1] - self.cu[k]) / (j + 1 - k)


class Persistence:
    def __init__(self, s, cfg):
        self.s = s

    def fit(self, train, test):
        return self

    def variants(self, j, steps):
        return {"persistence": {H: self.s.temp_raw[j] for H in steps}}


class RidgeModel:
    def __init__(self, s, cfg):
        self.s, self.cfg = s, cfg
        self.lags = [x // cfg["dt_min"] for x in cfg["ridge_lags_min"]]
        self.models = {}

    def feats(self, j, H, oracle):
        s = self.s
        T0 = s.temp_raw[j]
        cols = [T0]
        for l in self.lags:
            k = np.maximum(j - l, 0)
            cols.append(T0 - np.where(np.isfinite(s.temp_raw[k]), s.temp_raw[k], T0))
        cu, cs, ct, cr = [np.concatenate([[0], np.cumsum(np.nan_to_num(a))]) for a in (s.u, s.sp, s.tout, s.rad)]
        mean = lambda c, a, b: (c[b] - c[a]) / np.maximum(b - a, 1)
        for L in (4, 12):
            cols.append(mean(cu, np.maximum(j - L, 0), j + 1))
        e = np.minimum(j + H, s.n - 1)
        cols += [s.sp[j] - T0, s.tout[j], mean(cr, j, e), s.rad[j], s.u[j]]
        if oracle:
            cols += [mean(cu, j, e), mean(cs, j, e) - T0, mean(ct, j, e)]
        return np.column_stack(cols)

    def fit(self, train, test):
        s, c = self.s, self.cfg
        for oracle in (True, False):
            for h in c["horizons_h"]:
                H = h * 60 // c["dt_min"]
                j = s.origins(train, c["ridge_stride_min"] // c["dt_min"], H, test)
                j = j[s.pair_valid(j, H, False)]
                X = self.feats(j, H, oracle)
                sc = StandardScaler().fit(X)
                self.models[(oracle, H)] = (sc, RidgeCV(alphas=c["ridge_alphas"]).fit(sc.transform(X), s.temp_raw[j + H] - s.temp_raw[j]))
        return self

    def variants(self, j, steps):
        out = {}
        for oracle, name in ((True, "ridge"), (False, "ridge_noor")):
            out[name] = {H: self.s.temp_raw[j] + self.models[(oracle, H)][1].predict(self.models[(oracle, H)][0].transform(self.feats(j, H, oracle))) for H in steps}
        return out


class GreyBox:
    def __init__(self, kind, s, cfg):
        self.kind, self.s, self.cfg = kind, s, cfg
        self.sp = cfg["grey"][kind]

    def simulate(self, p, j, nsteps, sample, hold=False):
        s, c = self.s, self.cfg
        h = c["dt_min"] / 60.0
        P = dict(zip(self.sp["names"], p))
        sub = self.sp["sub"]
        hs = h / sub
        T0 = s.temp_raw[j]
        two = self.kind == "2r2c"
        u0 = s.recent_valve(j)
        a = T0.copy()
        if two:
            m = T0 + P["d0"] * u0
            w = P["w"]
        out = {}
        for k in range(nsteps):
            idx = np.minimum(j + k, s.n - 1)
            u = u0 if hold else s.u[idx]
            to, wi, ra = s.tout[idx], s.wind[idx], s.rad[idx]
            amb = P["b2"] + P["b3"] * wi
            gain = P["b4"] * ra / 100.0 + P["c"]
            for _ in range(sub):
                if two:
                    au = P["a1"] * u
                    dm = -(au + P["a2"]) * m + P["a2"] * a + au * P["ts"]
                    da = P["b1"] * m - (P["b1"] + amb) * a + amb * to + gain
                    m, a = m + hs * dm, a + hs * da
                else:
                    a = a + hs * (-amb * (a - to) + P["a1"] * u * (P["ts"] - a) + gain)
            if (k + 1) in sample:
                out[k + 1] = w * m + (1 - w) * a if two else a
        return out

    def fit(self, train, test):
        s, c = self.s, self.cfg
        Hmax = max(c["horizons_h"]) * 60 // c["dt_min"]
        step = c["fit_sample_min"] // c["dt_min"]
        sample = set(range(step, Hmax + 1, step))
        j = s.origins(train, c["fit_stride_h"] * 60 // c["dt_min"], Hmax, test)
        j = j[s.pair_valid(j, 1, True)]
        masks = {k: s.pair_valid(j, k, True) for k in sample}
        tgt = {k: s.temp_raw[np.minimum(j + k, s.n - 1)] for k in sample}

        def resid(p):
            sim = self.simulate(p, j, Hmax, sample)
            r = np.concatenate([np.where(masks[k], sim[k] - tgt[k], 0.0) for k in sorted(sample)])
            return np.nan_to_num(r, nan=50.0, posinf=50.0, neginf=-50.0) / np.sqrt(len(sample))

        sol = least_squares(resid, np.array(self.sp["x0"], float), bounds=(self.sp["lo"], self.sp["hi"]), x_scale="jac", max_nfev=c["max_nfev"])
        self.p = sol.x
        return self

    def variants(self, j, steps):
        return {self.kind + sfx: {H: v for H, v in self.simulate(self.p, j, max(steps), set(steps), hold).items()} for sfx, hold in (("", False), ("_hold", True))}

    def params(self):
        d = dict(zip(self.sp["names"], map(float, self.p)))
        d["at_bound"] = [n for n, v, lo, hi in zip(self.sp["names"], self.p, self.sp["lo"], self.sp["hi"]) if min(v - lo, hi - v) <= self.cfg["bound_tol"] * (hi - lo)]
        return d


class KalmanModel:
    def __init__(self, s, cfg):
        self.s, self.cfg = s, cfg
        self.tc = copy.deepcopy(TRAIN_CFG["thermal"])
        self.tc["dt_s"] = cfg["dt_min"] * 60.0
        self.tc["max_nfev"] = cfg["kalman_nfev"]
        for k, (lo, hi) in cfg["kalman_bounds"].items():
            self.tc["params"][k] = [min(max(self.tc["params"][k][0], lo), hi), lo, hi]
        self.tc["params"]["a2"][0], self.tc["params"]["b1"][0] = 2.0, 1.0

    def data(self, y):
        s = self.s
        yi = pd.Series(y).interpolate(limit_direction="both").to_numpy()
        return TH.RoomData("room", 0, 0.0, self.cfg["dt_min"] * 60.0, y.copy(), yi, s.u, s.sp, s.tout, s.wind, s.rad, s.night, {}, {})

    def fit(self, train, test):
        s = self.s
        f, _ = TH.fit(self.data(np.where(np.isin(s.block, train) & ~s.bad_in, s.y, np.nan)), "rc2", self.tc)
        self.p = f.p
        return self

    def variants(self, j, steps):
        s = self.s
        d = self.data(np.where(s.bad_in, np.nan, s.y))
        _, _, _, xs, _ = TH.kalman(self.p, d, "rc2", self.tc, collect=True)
        A = [np.asarray(x) for x in TH.step_terms(self.p, "rc2", d.u, d.tout, d.wind, d.rad, d.night, d.nb, d.h)]
        w = self.p["w"]
        x1, x2 = xs[j, 0].copy(), xs[j, 1].copy()
        out = {}
        for k in range(max(steps)):
            idx = np.minimum(j + k, s.n - 1)
            x1, x2 = A[0][idx] * x1 + A[1][idx] * x2 + A[4][idx], A[2][idx] * x1 + A[3][idx] * x2 + A[5][idx]
            if (k + 1) in steps:
                out[k + 1] = w * x1 + (1 - w) * x2
        return {"kalman_rc2": out}

    def params(self):
        d = {k: float(v) for k, v in self.p.items()}
        d["at_bound"] = [k for k, v in d.items() if k in self.tc["params"] and min(v - self.tc["params"][k][1], self.tc["params"][k][2] - v) <= self.cfg["bound_tol"] * (self.tc["params"][k][2] - self.tc["params"][k][1])]
        return d


MODELS = {"persistence": Persistence, "ridge": RidgeModel, "1r1c": lambda s, c: GreyBox("1r1c", s, c), "2r2c": lambda s, c: GreyBox("2r2c", s, c), "kalman_rc2": KalmanModel}


def run_room(args):
    room, df, cfg, tz = args
    t0 = time.time()
    s = RoomSeries(df, cfg, tz)
    steps = [h * 60 // cfg["dt_min"] for h in cfg["horizons_h"]]
    rows, params = [], {}
    for fold in range(cfg["folds"]):
        train = [b for b in range(cfg["folds"]) if b != fold]
        j = s.origins([fold], cfg["eval_stride_h"] * 60 // cfg["dt_min"], 0)
        for name, mk in MODELS.items():
            try:
                m = mk(s, cfg).fit(train, fold)
                preds = m.variants(j, steps)
            except Exception as e:
                print(room, name, fold, "ERR", repr(e)[:200])
                continue
            if hasattr(m, "params"):
                params[f"{name}_{fold}"] = m.params()
            for vname, pred in preds.items():
                for H in steps:
                    tg = s.temp_raw[np.minimum(j + H, s.n - 1)]
                    for nowin in (False, True):
                        v = s.pair_valid(j, H, nowin)
                        rows += [(room, vname, H * cfg["dt_min"] // 60, fold, nowin, float(x)) for x in pred[H][v] - tg[v]]
        print(room, "fold", fold, round(time.time() - t0), "s", flush=True)
    return room, rows, params


class Ladder:
    def __init__(self, cfg=CONFIG, frame=None):
        self.cfg, self.c = cfg, cfg["ladder"]
        self.out = f"{cfg['out']}/ladder"
        self.frame = frame

    def run(self):
        os.makedirs(self.out, exist_ok=True)
        df = self.frame if self.frame is not None else pd.read_parquet(f"{self.cfg['out']}/frame.parquet")
        rooms = list(df.room.cat.categories if hasattr(df.room, "cat") else df.room.unique())
        jobs = [(r, df[df.room == r].copy(), self.c, self.cfg["tz"]) for r in rooms]
        if self.c["workers"] > 1:
            with ProcessPoolExecutor(min(self.c["workers"], len(jobs))) as ex:
                res = list(ex.map(run_room, jobs))
        else:
            res = [run_room(j) for j in jobs]
        e = pd.DataFrame([x for _, r, _ in res for x in r], columns=["room", "model", "h", "fold", "nowin", "err"])
        e.to_parquet(f"{self.out}/errors.parquet")
        jdump({r: p for r, _, p in res}, f"{self.out}/params.json")
        self.errors = e
        return e

    def tables(self, e):
        rm = lambda x: float(np.sqrt(np.mean(np.square(x))))
        out = {}
        for nowin, tag in ((False, "all"), (True, "nowin")):
            g = e[e.nowin == nowin]
            t = g.groupby(["room", "model", "h"]).err.apply(rm).unstack("h").round(3)
            n = g[g.model == "persistence"].groupby(["room", "h"]).size().unstack("h")
            t.to_csv(f"{self.out}/rmse_{tag}.csv")
            n.to_csv(f"{self.out}/n_{tag}.csv")
            g.groupby(["room", "model", "h", "fold"]).err.apply(rm).groupby(["room", "model", "h"]).agg(["median", "max"]).round(3).to_csv(f"{self.out}/rmse_fold_{tag}.csv")
            win = {}
            for (room, h), x in t.stack().rename("rmse").reset_index().groupby(["room", "h"]):
                best = x.rmse.min()
                win[(room, h)] = "+".join(x[x.rmse <= best + self.c["tie_tol"]].model)
            pd.Series(win).unstack(level=1).to_csv(f"{self.out}/winners_{tag}.csv")
            out[tag] = (t, n)
        return out

    def verdict(self, t, grey, rivals):
        c = self.c["criterion"]
        hs, hl = c["h_short"], c["h_long"]
        rooms = t.index.get_level_values(0).unique()
        res = {}
        for m in grey + ["best_per_room"]:
            wins, l24 = {}, {}
            for room in rooms:
                r = t.loc[room]
                gm = r.loc[[g for g in grey if g in r.index]]
                v = {h: (gm[h].min() if m == "best_per_room" else r.loc[m, h]) for h in (hs, hl)}
                wins[room] = bool(all(v[h] < r.loc[x, h] for h in (hs, hl) for x in rivals))
                l24[room] = round(float(v[hl]), 3)
            res[m] = {"rooms_beating_all": sum(wins.values()), "per_room": wins, "rmse24": l24, "pass": bool(sum(wins.values()) >= c["rooms_min"] and all(x < c["rmse_max"] for x in l24.values()))}
        return res

    def summarize(self):
        e = self.run()
        tabs = self.tables(e)
        out = {}
        for tag in ("all", "nowin"):
            out[tag] = {name: self.verdict(tabs[tag][0], v["grey"], v["rivals"]) for name, v in self.c["verdicts"].items()}
            jdump(out[tag], f"{self.out}/verdict_{tag}.json")
        out["rmse_all"] = tabs["all"][0]
        out["n_all"] = tabs["all"][1]
        return out


class Stretches:
    def __init__(self, cfg, tz, df):
        self.cfg, self.tz = cfg, tz
        d = df.copy()
        d["room"] = d.room.astype(str)
        d.loc[d.temp < cfg["temp_min"], "temp"] = np.nan
        self.d = d
        self.temp = d.pivot(index="ts", columns="room", values="temp")
        self.tout = d[d.room == d.room.iloc[0]].set_index("ts").tout
        self.rooms = sorted(d.room.unique())
        self.supply_rooms = sorted(d[d.supply_off].room.unique())

    def find(self):
        out, c = [], self.cfg
        for room, g in self.d.groupby("room"):
            g = g.set_index("ts").sort_index()
            h = g.index.tz_convert(self.tz).hour
            night = (h >= c["night"][0]) | (h < c["night"][1])
            base = ~g.window_open & ~g.fault & g.temp.notna()
            masks = {"supply": base & g.supply_off, "zero": base & (g.demand == 0) & night}
            for kind, m in masks.items():
                grp = (m != m.shift()).cumsum()
                for _, s in g[m].groupby(grp[m]):
                    hours = len(s) * c["dt_h"]
                    if hours >= c["min_h"][kind]:
                        out.append({"room": room, "kind": kind, "t0": s.index[0], "t1": s.index[-1], "hours": hours})
        return pd.DataFrame(out, columns=["room", "kind", "t0", "t1", "hours"])


class CoolModel:
    def __init__(self, cfg, st):
        self.cfg, self.st = cfg, st

    def obs(self, row):
        return self.st.temp.loc[row.t0:row.t1, row.room].values

    def ambient(self, row, w):
        to = self.st.tout.loc[row.t0:row.t1]
        others = self.st.temp.loc[row.t0:row.t1].drop(columns=row.room).mean(axis=1).fillna(to)
        return (w * to + (1 - w) * others).values

    def simulate(self, T0, tau, ta):
        a = np.exp(-self.cfg["dt_h"] / tau)
        x = np.empty(len(ta))
        x[0] = T0
        for i in range(1, len(ta)):
            x[i] = ta[i - 1] + (x[i - 1] - ta[i - 1]) * a
        return x

    def fit(self, row, w):
        y, ta = self.obs(row), self.ambient(row, w)
        lo, hi = self.cfg["tau_bounds"]
        best = None
        for t in self.cfg["tau_starts"]:
            r = least_squares(lambda p: self.simulate(p[0], p[1], ta) - y, [y[0], t], bounds=([y[0] - 2, lo], [y[0] + 2, hi]))
            if best is None or r.cost < best.cost:
                best = r
        return best.x[1], float(np.sqrt(2 * best.cost / len(y)))

    def predict_rmse(self, row, tau, w):
        y = self.obs(row)
        p = self.simulate(y[0], tau, self.ambient(row, w))
        return float(np.sqrt(np.mean((p - y) ** 2))), float(np.sqrt(np.mean((y[0] - y) ** 2)))


class Cooldown:
    def __init__(self, cfg=CONFIG, frame=None):
        self.cfg, self.c = cfg, cfg["cooldown"]
        self.out = f"{cfg['out']}/cooldown"
        self.frame = frame

    def stats(self, tau):
        tau = np.asarray(tau, float)
        n = len(tau)
        med = float(np.median(tau)) if n else None
        return {"n": n, "median": med, "cv": float(tau.std(ddof=1) / tau.mean()) if n > 1 else None,
                "mad_cv": float(1.4826 * np.median(np.abs(tau - med)) / med) if n > 1 else None}

    def variant(self, m, s, name, v):
        rows = []
        for room in self.st.rooms:
            sr = s[(s.room == room) & s.kind.isin(v["kinds"]) & (s["drop"] >= v["min_drop"])].reset_index(drop=True)
            if len(sr) < self.c["min_stretches"]:
                continue
            best = None
            for w in v["ws"]:
                fits = [m.fit(r, w) for r in sr.itertuples()]
                taus = np.array([f[0] for f in fits])
                errs = np.array([m.predict_rmse(r, np.median(np.delete(taus, i)), w) for i, r in enumerate(sr.itertuples())])
                score = float(np.sqrt(np.mean(errs[:, 0] ** 2)))
                if best is None or score < best[0]:
                    best = (score, w, taus, errs, fits)
            _, w, taus, errs, fits = best
            for i, r in enumerate(sr.itertuples()):
                rows.append({"variant": name, "room": room, "kind": r.kind, "t0_local": str(r.t0_local), "hours": r.hours, "drop": r.drop, "tout": r.tout_mean,
                             "w": w, "tau_h": taus[i], "fit_rmse": fits[i][1], "cv_rmse": errs[i, 0], "persist_rmse": errs[i, 1]})
        return rows

    def run(self):
        os.makedirs(self.out, exist_ok=True)
        df = self.frame if self.frame is not None else pd.read_parquet(f"{self.cfg['out']}/frame.parquet")
        self.st = Stretches(self.c, self.cfg["tz"], df)
        m = CoolModel(self.c, self.st)
        s = self.st.find()
        s["drop"] = [self.st.temp.loc[r.t0:r.t1, r.room].iloc[0] - self.st.temp.loc[r.t0:r.t1, r.room].iloc[-1] for r in s.itertuples()]
        s["tout_mean"] = [self.st.tout.loc[r.t0:r.t1].mean() for r in s.itertuples()]
        s["t0_local"] = s.t0.dt.tz_convert(self.cfg["tz"])
        rows = [x for name, v in self.c["variants"].items() for x in self.variant(m, s, name, v)]
        df = pd.DataFrame(rows)
        df.to_csv(f"{self.out}/tau_per_stretch.csv", index=False)
        s.to_csv(f"{self.out}/stretches.csv", index=False)
        lo, hi = self.c["interior"]
        summ = []
        for (v, room), g in df.groupby(["variant", "room"]):
            inner = g[(g.tau_h > lo) & (g.tau_h < hi)]
            summ.append({"variant": v, "room": room, "w": g.w.iloc[0], **self.stats(g.tau_h), "n_interior": len(inner), "cv_interior": self.stats(inner.tau_h)["cv"],
                         "heldout_rmse": float(np.sqrt((g.cv_rmse ** 2).mean())), "persist_rmse": float(np.sqrt((g.persist_rmse ** 2).mean())),
                         "median_fit_rmse": float(g.fit_rmse.median()), "mean_drop": float(g["drop"].mean()), "mean_hours": float(g.hours.mean())})
        sm = pd.DataFrame(summ, columns=["variant", "room", "w", "n", "median", "cv", "mad_cv", "n_interior", "cv_interior", "heldout_rmse", "persist_rmse", "median_fit_rmse", "mean_drop", "mean_hours"])
        sm["pass"] = (sm.cv < self.c["cv_max"]) & (sm.heldout_rmse < self.c["rmse_max"])
        sm.to_csv(f"{self.out}/summary.csv", index=False)
        counts = s.assign(usable=s["drop"] >= self.c["variants"]["tout"]["min_drop"]).groupby(["room", "kind"]).agg(n=("hours", "size"), usable=("usable", "sum")).reset_index()
        jdump({"stretches": counts.to_dict("records"), "supply_rooms": self.st.supply_rooms, "summary": sm.round(3).to_dict("records")}, f"{self.out}/summary.json")
        return sm


class HeatRoom:
    def __init__(self, name, g, supply_col):
        g = g.reset_index(drop=True)
        self.name, self.g = name, g
        self.t = g.temp.to_numpy(float)
        self.d = g.demand.to_numpy(float) / 100
        self.sp = g.setpoint.where(g.setpoint >= 5).to_numpy(float)
        self.to = g.tout.to_numpy(float)
        self.fault, self.win = g.fault.to_numpy(bool), g.window_open.to_numpy(bool)
        self.sup = g[supply_col if supply_col in g else "supply_off"].to_numpy(bool)
        self.bad = self.fault | self.win | self.sup
        self.ts = g.ts


class Ramps:
    def __init__(self, room, cfg):
        self.r, self.cfg = room, cfg

    def find(self):
        r, c, out = self.r, self.cfg, []
        for i in range(1, len(r.t) - 1):
            if not (r.sp[i] - r.sp[i - 1] >= c["min_rise"] and r.sp[i - 1] >= c["min_prev_sp"]):
                continue
            if not r.t[i] < r.sp[i] - c["min_gap"] or r.bad[i]:
                continue
            j, st, why = i, "cens", ""
            while j < min(i + c["max_steps"], len(r.t) - 1):
                j += 1
                if r.bad[j] or np.isnan(r.sp[j]) or abs(r.sp[j] - r.sp[i]) > 0.01 or np.isnan(r.t[j]):
                    st = "abort"
                    why = "+".join(n for n, a in (("fault", r.fault), ("window", r.win), ("supply", r.sup)) if a[j]) or "setpoint"
                    break
                if r.t[j] >= r.sp[i] - c["hit_tol"]:
                    st = "hit"
                    break
            out.append({"room": r.name, "i": i, "j": j, "status": st, "why": why, "ts": r.ts[i], "sp0": r.sp[i - 1], "sp1": r.sp[i], "t0": r.t[i], "tout": r.to[i], "min": (j - i) * 5})
        return pd.DataFrame(out)


class HeatModel:
    def __init__(self, cfg):
        self.cfg = cfg

    def samples(self, r, excl, keep=None):
        L, h = self.cfg["lag"], self.cfg["dt_h"]
        n = len(r.t)
        idx = np.arange(0, n - L)
        dT = (r.t[idx + L] - r.t[idx]) / (L * h)
        dm = np.array([np.mean(r.d[i:i + L]) for i in idx])
        gap, spg = r.to[idx] - r.t[idx], r.sp[idx] - r.t[idx]
        ok = ~np.isnan(dT) & ~np.isnan(dm) & ~np.isnan(gap) & ~np.isnan(spg)
        for k in range(L + 1):
            ok &= ~r.bad[np.minimum(idx + k, n - 1)]
        if len(excl):
            m = np.zeros(n, bool)
            for a, b in excl:
                m[max(a - self.cfg["margin"], 0):b + self.cfg["margin"] + L] = True
            ok &= ~m[idx]
        if keep is not None:
            m = np.zeros(n, bool)
            for a, b in keep:
                m[a:max(b - L, a) + 1] = True
            ok &= m[idx]
        return dT[ok], dm[ok], gap[ok], spg[ok], r.d[idx][ok]

    def fit(self, r, excl, keep=None):
        dT, dm, gap, spg, d0 = self.samples(r, excl, keep)
        heat = spg > 0.1
        self.p = np.linalg.lstsq(np.c_[dm, gap][heat], dT[heat], rcond=None)[0]
        s = (spg > 0.0) & (spg < 3)
        self.q = np.linalg.lstsq(np.c_[np.ones(s.sum()), spg[s]], d0[s], rcond=None)[0]
        self.dmean = float(np.nanmedian(d0[s & (d0 > 0.05)]))
        return self

    def demand(self, spg, mode):
        return self.dmean if mode == "const" else float(np.clip(self.q[0] + self.q[1] * spg, 0, 1))

    def simulate(self, t0, sp, tout, mode="closed"):
        b, k = self.p
        t = t0
        for s in range(1, self.cfg["max_steps"] * 2 + 1):
            t = t + (b * self.demand(sp - t, mode) + k * (tout - t)) * self.cfg["dt_h"]
            if t >= sp - self.cfg["hit_tol"]:
                return s * 5
        return np.nan


def kaplan_meier(durations, observed, t):
    d, o = np.asarray(durations, float), np.asarray(observed, bool)
    s = 1.0
    for x in np.unique(d[o & (d <= t)]):
        s *= 1 - ((d == x) & o).sum() / (d >= x).sum()
    return float(s)


class Heatup:
    def __init__(self, cfg=CONFIG, frame=None):
        self.cfg, self.c = cfg, cfg["heatup"]
        self.out = f"{cfg['out']}/heatup"
        self.frame = frame

    def metrics(self, df, col):
        e = (df[col] - df["min"]).dropna()
        return {"n": int(len(df)), "n_pred": int(len(e)), "within15": float((e.abs() <= self.c["tol_min"]).sum() / max(len(df), 1)),
                "medAE": float(e.abs().median()) if len(e) else None, "bias": float(e.mean()) if len(e) else None}

    def run(self):
        os.makedirs(self.out, exist_ok=True)
        d = self.frame if self.frame is not None else pd.read_parquet(f"{self.cfg['out']}/frame.parquet")
        self.rooms = {n: HeatRoom(n, g, self.c["supply_col"]) for n, g in d.groupby("room", observed=True)}
        rows, params, allramps = [], {}, []
        for n, r in self.rooms.items():
            rp = Ramps(r, self.c).find()
            allramps.append(rp)
            hit = rp[rp.status == "hit"] if len(rp) else rp
            for _, x in hit.iterrows():
                o = hit[hit.i != x.i]
                row = {**x.to_dict(), "base": float(np.median(o["min"])), "fixed": float(self.c["fixed_min"])}
                row["reg"] = float(np.polyval(np.polyfit(o.sp1 - o.t0, o["min"], 1), x.sp1 - x.t0)) if len(o) > 2 else np.nan
                for sc in self.c["scopes"]:
                    m = HeatModel(self.c).fit(r, [(x.i, x.j)], None if sc == "all" else list(zip(o.i, o.j)))
                    row["pred_" + sc] = m.simulate(x.t0, x.sp1, x.tout, "closed")
                    row["const_" + sc] = m.simulate(x.t0, x.sp1, x.tout, "const")
                rows.append(row)
            full = HeatModel(self.c).fit(r, [], list(zip(hit.i, hit.j)))
            params[n] = {"b": float(full.p[0]), "k": float(full.p[1]), "k_negative": bool(full.p[1] < 0), "dmean": full.dmean, "n_hit": len(hit),
                         "n_abort": int((rp.status == "abort").sum()) if len(rp) else 0, "n_cens": int((rp.status == "cens").sum()) if len(rp) else 0, "model": full}
        self.res, self.params, self.ramps = pd.DataFrame(rows), params, pd.concat(allramps, ignore_index=True)
        return self

    def preheat(self):
        return {n: {sp: {mode: p["model"].simulate(sp - self.c["preheat_rise"], sp, self.c["preheat_tout"], mode) for mode in ("closed", "const")} for sp in (20.0, 21.0, 22.0)} for n, p in self.params.items()}

    def survival(self):
        rp = self.ramps.assign(gap=lambda x: x.sp1 - x.t0)
        t = self.c["km_min"]
        out = {}
        for tag, g in (("all", rp), ("gap_2_2.5", rp[(rp.gap >= 2) & (rp.gap < 2.5)]), ("gap_ge_2.5", rp[rp.gap >= 2.5])):
            hit = g[g.status == "hit"]
            out[tag] = {"hit": len(hit), "abort": int((g.status == "abort").sum()), "naive_p_over": float((hit["min"] > t).mean()) if len(hit) else None,
                        "km_p_over": kaplan_meier(g["min"], g.status == "hit", t) if len(g) else None}
        out["abort_reasons"] = rp[rp.status == "abort"].why.value_counts().to_dict()
        return out

    def report(self):
        c, res = self.c, self.res
        rep = {"params": {n: {k: v for k, v in p.items() if k != "model"} for n, p in self.params.items()}, "metrics": {}}
        cols = ("base", "fixed", "reg", "pred_all", "const_all", "pred_ramp", "const_ramp")
        for col in cols:
            rep["metrics"][col] = {"all": self.metrics(res, col), **{n: self.metrics(g, col) for n, g in res.groupby("room")}}
        res["gap"] = res.sp1 - res.t0
        emp = res[(res.gap >= c["lead_gap"][0]) & (res.gap <= c["lead_gap"][1])]
        rep["empirical_lead"] = {n: {"n": len(g), "median": float(g["min"].median()), "p80": float(g["min"].quantile(.8)), "tout_med": float(g.tout.median())} for n, g in emp.groupby("room")}
        rep["empirical_lead"]["all"] = {"n": len(emp), "median": float(emp["min"].median()), "p80": float(emp["min"].quantile(.8))}
        rep["metrics_tout_lt5"] = {col: self.metrics(res[res.tout < 5], col) for col in cols}
        rep["preheat_min_2K_at_0C"] = self.preheat()
        rep["survival"] = self.survival()
        ok = lambda m: bool(m["within15"] >= c["crit_within"] and m["medAE"] is not None and m["medAE"] < c["crit_med"])
        rep["criterion"] = {"model": ok(rep["metrics"]["const_ramp"]["all"]), "model_closed": ok(rep["metrics"]["pred_ramp"]["all"]), "median_baseline": ok(rep["metrics"]["base"]["all"]),
                            "fixed_baseline": ok(rep["metrics"]["fixed"]["all"])}
        if c["special_day"]:
            loc = res.ts.dt.tz_convert(self.cfg["tz"]).dt.strftime("%Y-%m-%d")
            sd = res[loc == c["special_day"]]
            rep["special_day"] = sd[["room", "sp0", "sp1", "t0", "min", "base", "pred_all", "pred_ramp"]].to_dict("records")
        res.to_csv(f"{self.out}/ramps.csv", index=False)
        self.ramps.to_csv(f"{self.out}/ramps_all.csv", index=False)
        jdump(rep, f"{self.out}/report.json")
        return rep


def run(cfg=CONFIG, steps=None):
    steps = steps or cfg["steps"]
    os.makedirs(cfg["out"], exist_ok=True)
    df = Frame(cfg).save(cfg["out"]) if "frame" in steps else pd.read_parquet(f"{cfg['out']}/frame.parquet")
    res = {}
    if "ladder" in steps:
        res["ladder"] = Ladder(cfg, df).summarize()
    if "cooldown" in steps:
        res["cooldown"] = Cooldown(cfg, df).run()
    if "heatup" in steps:
        res["heatup"] = Heatup(cfg, df).run().report()
    return res


if __name__ == "__main__":
    run()
