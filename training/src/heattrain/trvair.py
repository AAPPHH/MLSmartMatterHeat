import bisect
import glob
import json
import math
import sys
from pathlib import Path
import numpy as np
import pandas as pd
import pyarrow.ipc as ipc
from scipy.signal import lfilter
from heattrain.thermal import RoomMap

ROOT = Path(__file__).resolve().parents[3]
CONFIG = {
    "raw": ROOT / "data" / "offline" / "raw",
    "out": ROOT / "data" / "offline" / "trvair",
    "nodes": None,
    "remap": {"pre_min": 30, "pad_min": 180},
    "warm_min": 240,
    "sensor_kinds": ["air", "climate"],
    "truth_from": "2026-11-09T19:30",
    "events_from": "2026-11-24T00:00",
    "step_min": 5,
    "ffill_min": 90,
    "taus_min": [10.0, 30.0, 90.0, 240.0],
    "slope_min": [30, 90],
    "ema_trv_min": 60.0,
    "burst": {"demand": 40.0, "window_min": 90},
    "dem_lag_min": 0,
    "ridge_alpha": 30.0,
    "xgb": {"n_estimators": 150, "max_depth": 3, "learning_rate": 0.05, "subsample": 0.8, "min_child_weight": 20, "random_state": 0},
    "xgb_win_margin": 0.05,
    "crit": {"mae_gain": 0.30, "bias_gain": 0.50},
    "window_excl_pad_min": [10, 30],
    "label": {"pre_min": 20, "post_min": 20, "drop_k": 0.5, "co2_outdoor": 420.0, "co2_drop": 150.0, "co2_frac": 0.25, "ah_drop": 1.5, "null_samples": 4000, "null_seed": 0, "null_exclude_min": 60},
    "rule": {"win_min": 20, "decay_per_h_k": 0.03, "grid_drop": [0.2, 0.3, 0.4, 0.5, 0.7, 1.0, 1.5], "refractory_min": 60, "match_min": [-15, 10], "truth_gap_min": 60},
    "close": {"max_min": 90, "min_min": 10, "grid_rebound": [0.05, 0.1, 0.15, 0.2, 0.3, 0.5], "grid_stall": [5, 10, 15, 20, 30], "truth_rebound": 0.1, "timeout_min": 20, "grid_timeout": [5, 10, 15, 20, 30, 45, 60], "reopen_gap_min": 60},
    "drop1k": {"drop_k": 1.0, "lookback_min": 20.0, "carry_min": 90.0, "decay_per_h_k": 0.03, "refractory_min": 60.0, "fresh_min": 5.0, "close_default_min": 20.0, "close_min": {"kueche": 12.0, "schlafzimmer": 30.0}, "weather_max_age_min": 180.0, "temp_valid": [0.0, 45.0], "timeout_grid": [5, 10, 15, 20, 25, 30, 35, 40, 45], "min_episodes": 10, "keep_cost_ratio": 1.1, "keep_dist_min": 5.0, "criteria": {"precision_min": 0.70, "parity_precision": 0.05}},
    "wohn": {"from": "2026-12-06T05:00", "to": "2026-12-06T09:30"},
    "shadow": {"from": "2026-12-06T20:04", "parity_min": 5, "criteria": {"min_episodes": 10, "parity": 0.90, "precision_min": 0.70, "fa_per_room_day_max": 0.2}},
}


def stamp(text):
    return pd.Timestamp(text, tz="UTC")


def secs(index):
    return np.asarray((pd.DatetimeIndex(index) - pd.Timestamp(0, tz="UTC")).total_seconds())


def read_arrows(path):
    out = []
    with open(path, "rb") as f:
        try:
            r = ipc.open_stream(f)
            while True:
                try:
                    out.append(r.read_next_batch())
                except StopIteration:
                    break
                except Exception:
                    break
        except Exception:
            pass
    return out


class Lake:
    def __init__(self, cfg):
        self.cfg = cfg
        cfg["out"].mkdir(parents=True, exist_ok=True)

    def table(self, name, cols, refresh=False):
        cache = self.cfg["out"] / f"cache_{name}.pkl"
        files = sorted(glob.glob(str(self.cfg["raw"] / name / "*.arrows")))
        newest = max((Path(x).stat().st_mtime for x in files), default=0.0)
        if cache.exists() and not refresh and cache.stat().st_mtime >= newest:
            return pd.read_pickle(cache)
        parts = [b.select(cols).to_pandas() for p in files for b in read_arrows(p)]
        df = pd.concat(parts, ignore_index=True).sort_values("ts").reset_index(drop=True)
        df.to_pickle(cache)
        return df

    def attrs(self):
        a = self.table("attribute_reports", ["ts", "node", "cluster", "attribute", "v_i64", "v_f64"])
        return a[a.cluster == 513]

    def readings(self, nodes):
        d = self.table("device_readings", ["ts", "node", "cluster", "attribute", "value"])
        return d[(d.attribute == 0) & d.cluster.isin([1026, 1029, 1037]) & d.node.isin(nodes)]

    def meta(self):
        if not glob.glob(str(self.cfg["raw"] / "meta" / "*.arrows")):
            return []
        m = self.table("meta", ["key", "value", "valid_from"])
        return [(k, v, t.timestamp()) for k, v, t in zip(m.key.astype(str), m.value, m.valid_from)]

    def weather(self):
        w = self.table("weather", ["ts", "kind", "temp_c"])
        return w[w.kind == "obs"].drop_duplicates("ts").set_index("ts").temp_c

    def events(self):
        e = self.table("events", ["ts", "kind", "node", "detail"])
        e = e[e.kind.astype(str).str.startswith("window_")].copy()
        e["kind"] = e.kind.astype(str)
        e["room"] = [json.loads(x).get("room") if x else None for x in e.detail]
        e["detector"] = [json.loads(x).get("detector") if x else None for x in e.detail]
        return e


def _ffill(s, index, limit_min):
    pos = np.searchsorted(s.index.values, index.values, side="right") - 1
    ok = pos >= 0
    age = np.where(ok, (index.values - s.index.values[np.clip(pos, 0, None)]) / np.timedelta64(1, "m"), np.inf)
    v = np.where(ok & (age <= limit_min), s.values[np.clip(pos, 0, None)], np.nan)
    return pd.Series(v, index=index)


def ema(x, tau, dt=1.0):
    a = np.exp(-dt / tau)
    x = np.nan_to_num(np.asarray(x, float))
    return lfilter([1 - a], [1, -a], x)


def rolling_max(x, n):
    return pd.Series(x).rolling(n, min_periods=1).max().values


def lagdiff(x, n):
    out = np.full(len(x), np.nan)
    out[n:] = np.asarray(x)[n:] - np.asarray(x)[:-n]
    return out


def shift(x, n):
    x = np.asarray(x, float)
    return np.concatenate([np.full(n, x[0]), x[: len(x) - n]]) if n > 0 else x


def feature_frame(trv, dem, sp, out, cfg):
    taus = cfg["taus_min"]
    lag = cfg["dem_lag_min"]
    dem0 = dem
    dem = shift(np.nan_to_num(dem, nan=0.0), lag)
    f = {f"ed{int(t)}": ema(dem, t) for t in taus}
    f["trv_out"] = trv - out
    f["sp_trv"] = np.clip(sp - trv, -10, 10)
    for n in cfg["slope_min"]:
        f[f"d{n}"] = lagdiff(trv, n) * 60.0 / n
    f["trv_ema"] = trv - ema(pd.Series(trv).ffill().bfill().values, cfg["ema_trv_min"])
    f["burst_max"] = rolling_max(np.nan_to_num(dem0), cfg["burst"]["window_min"])
    pos = shift(np.clip(sp - trv, 0, 10), lag)
    for t in (10, 30, 90):
        f[f"esp{t}"] = np.where(np.isnan(sp) | np.isnan(trv), np.nan, ema(pos, t))
    for n in (30, 90):
        f[f"mx{n}"] = rolling_max(np.nan_to_num(dem), n)
    f["trv_c"] = trv
    return f


FEATURES = ["ed10", "ed30", "ed90", "ed240", "d30", "d90", "trv_ema", "esp30", "esp90", "mx30", "mx90"]


class Ridge:
    def __init__(self, alpha):
        self.alpha = alpha

    def fit(self, X, y):
        self.mu, self.sd = X.mean(0), X.std(0) + 1e-9
        Z = (X - self.mu) / self.sd
        self.b0 = y.mean()
        self.w = np.linalg.solve(Z.T @ Z + self.alpha * len(Z) * np.eye(Z.shape[1]) / 1000.0, Z.T @ (y - self.b0))
        return self

    def predict(self, X):
        return self.b0 + ((X - self.mu) / self.sd) @ self.w


class Offset:
    def fit(self, X, y):
        self.b0 = y.mean()
        return self

    def predict(self, X):
        return np.full(len(X), self.b0)


class Boost:
    def __init__(self, params):
        self.params = params

    def fit(self, X, y):
        from xgboost import XGBRegressor
        self.m = XGBRegressor(**self.params).fit(X, y)
        return self

    def predict(self, X):
        return self.m.predict(X)


class Plant:
    def __init__(self, cfg, lake=None):
        self.cfg = cfg
        self.lake = lake or Lake(cfg)
        self.rm = RoomMap.from_meta(self.lake.meta(), cfg["nodes"], cfg)
        self.swaps = [pd.Timestamp(x, unit="s", tz="UTC") for x in self.rm.swaps]
        self.heads = sorted({n for m in self.rm.maps for ns in m.values() for n in ns})
        self.rooms = [r for r in self.rm.rooms if self.rm.nodes_of(r)]
        sens = [d for dv in self.rm.devs for d in dv.values() if d.get("kind") in cfg["sensor_kinds"] and d.get("room")]
        self.sensors, self.sensor_rooms = sorted({d["node"] for d in sens}), sorted({d["room"] for d in sens})

    def head_of(self, room, t):
        return self.rm.nodes_of(room, secs([t])[0])[0]

    def dropped(self, index):
        return ~self.rm.keep(secs(index))

    def sensor_series(self, index):
        d = self.lake.readings(self.sensors)
        d = d.assign(room=self.rm.device_rooms(d.node.values, secs(d.ts)))
        out = {}
        for room in self.sensor_rooms:
            g = d[d.room == room]
            cols = {}
            for name, cl, k in (("temp", 1026, 100.0), ("rh", 1029, 100.0), ("co2", 1037, 1.0)):
                x = g[g.cluster == cl]
                if len(x):
                    s = pd.Series(x.value.values / k, index=pd.DatetimeIndex(x.ts))
                    cols[name] = s.groupby(level=0).last()
            out[room] = cols
        return out

    def build(self):
        c = self.cfg
        a = self.lake.attrs()
        wx = self.lake.weather()
        t0 = stamp(c["truth_from"]).floor("1min")
        t1 = a.ts.max().floor("1min")
        idx = pd.date_range(t0, t1, freq="1min")
        sens = self.sensor_series(idx)
        out = _ffill(wx, idx, 180.0).ffill().bfill().values
        frames = {}
        for head in self.heads:
            g = a[a.node == head]
            def one(attr, scale):
                x = g[g.attribute == attr]
                v = np.where(x.v_i64.notna(), x.v_i64, x.v_f64) / scale
                return _ffill(pd.Series(v, index=pd.DatetimeIndex(x.ts)).groupby(level=0).last(), idx, c["ffill_min"]).values
            trv, dem, sp = one(0, 100.0), one(8, 1.0), one(18, 100.0)
            dem = np.where((dem >= 0) & (dem <= 100), dem, np.nan)
            cuts = [0] + [int(idx.searchsorted(x)) for x in self.swaps] + [len(idx)]
            parts = [pd.DataFrame(feature_frame(trv[a:b], dem[a:b], sp[a:b], out[a:b], c), index=idx[a:b]) for a, b in zip(cuts[:-1], cuts[1:]) if b > a]
            df = pd.concat(parts)
            df["warm"] = False
            for lo_, hi_ in zip(cuts[:-1], cuts[1:]):
                df.iloc[lo_ : min(lo_ + c["warm_min"], hi_), df.columns.get_loc("warm")] = True
            df["trv"], df["dem"], df["sp"], df["out"] = trv, dem, sp, out
            df["head"] = head
            df["room"] = self.rooms_for(head, idx)
            frames[head] = df
        self.index, self.sens, self.frames = idx, sens, frames
        return frames

    def rooms_for(self, head, idx):
        return self.rm.room_of(head, secs(idx))

    def air(self, room, kind, index, how="mean"):
        s = self.sens.get(room, {}).get(kind)
        if s is None:
            return pd.Series(np.nan, index=index)
        step = f"{self.cfg['step_min']}min"
        r = s.resample(step, label="right", closed="right").mean() if how == "mean" else s.resample(step, label="right", closed="right").last()
        return r.reindex(index)

    def samples(self):
        c = self.cfg
        step = c["step_min"]
        rows = []
        for head, df in self.frames.items():
            d = df[df.index.minute % step == 0].copy()
            d["air"] = np.nan
            for room in self.sensor_rooms:
                m = d.room == room
                if m.any():
                    d.loc[m, "air"] = self.air(room, "temp", d.index[m]).values
            rows.append(d)
        s = pd.concat(rows)
        s["drop"] = self.dropped(s.index) | s.warm.values
        return s


def excluded_by_windows(s, events, cfg):
    pre, post = cfg["window_excl_pad_min"]
    bad = np.zeros(len(s), bool)
    for _, e in events[events.kind == "window_episode"].iterrows():
        d = json.loads(e.detail)
        a, b = pd.Timestamp(d["start_ms"], unit="ms", tz="UTC") - pd.Timedelta(minutes=pre), pd.Timestamp(d["end_ms"], unit="ms", tz="UTC") + pd.Timedelta(minutes=post)
        bad |= (s.index >= a) & (s.index <= b) & (s.room.values == d["room"])
    return bad


class Estimator:
    def __init__(self, cfg):
        self.cfg = cfg

    def models(self):
        return {"offset": lambda: Offset(), "ridge": lambda: Ridge(self.cfg["ridge_alpha"]), "xgb": lambda: Boost(self.cfg["xgb"])}

    def usable(self, s, bad):
        m = s[FEATURES + ["trv"]].notna().all(axis=1).values & ~s["drop"].values & ~bad
        return m

    def fit(self, s, mask, name):
        t = s[mask]
        return self.models()[name]().fit(t[FEATURES].values, (t.air - t.trv).values)

    def estimate(self, model, s):
        return s.trv.values + model.predict(np.nan_to_num(s[FEATURES].values))

    def cross(self, s, bad, scheme):
        ok = self.usable(s, bad) & s.air.notna().values
        key = s.room.values if scheme == "room" else s["head"].values
        out = {n: np.full(len(s), np.nan) for n in self.models()}
        for g in np.unique(key[ok]):
            test, train = ok & (key == g), ok & (key != g)
            for n in out:
                out[n][test] = self.estimate(self.fit(s, train, n), s[test])
        out["raw"] = s.trv.values
        return out, ok

    def score(self, s, est, ok, keys):
        c = self.cfg
        r = s[ok][["room", "head", "air", "burst_max"]].copy()
        for n, v in est.items():
            r[n] = v[ok]
        r["burst"] = r.burst_max >= c["burst"]["demand"]
        rows = []
        for key, g in [("all", r)] + list(r.groupby(keys)):
            for n in est:
                e = g[n] - g.air
                b = g[g.burst]
                rows.append({"group": str(key), "model": n, "n": len(g), "mae": e.abs().mean(), "bias": e.mean(), "n_burst": len(b), "bias_burst": (b[n] - b.air).mean() if len(b) else np.nan, "mae_burst": (b[n] - b.air).abs().mean() if len(b) else np.nan})
        t = pd.DataFrame(rows)
        t["abs_bias_burst_k"] = t.bias_burst.abs()
        t["mae_gain_unweighted"] = np.nan
        sub = t[t.group != "all"]
        for n in est:
            m, a = sub[sub.model == n], t.model == n
            w = m.n_burst.sum()
            t.loc[a & (t.group == "all"), "abs_bias_burst_k"] = (m.abs_bias_burst_k.fillna(0) * m.n_burst).sum() / w if w else np.nan
        raw = t[t.model == "raw"].set_index("group")
        t["mae_gain"] = 1 - t.mae / t.group.map(raw.mae)
        t["bias_burst_gain"] = 1 - t.abs_bias_burst_k / t.group.map(raw.abs_bias_burst_k)
        for n in est:
            a = t.model == n
            t.loc[a & (t.group == "all"), "mae_gain_unweighted"] = 1 - sub[sub.model == n].mae.mean() / sub[sub.model == "raw"].mae.mean()
        t["bias_burst_gain_pooled_signed"] = 1 - t.bias_burst.abs() / t.group.map(raw.bias_burst.abs())
        t["met"] = (t.mae_gain >= c["crit"]["mae_gain"]) & (t.bias_burst_gain >= c["crit"]["bias_gain"]) & (t.model != "raw")
        t["met"] &= (t.group != "all") | (t.mae_gain_unweighted >= c["crit"]["mae_gain"])
        return t


def abs_humidity(t, rh):
    return 216.7 * (rh / 100.0 * 6.112 * np.exp(17.62 * t / (243.12 + t))) / (273.15 + t)


def dedupe(times, gap_min):
    out, last = [], None
    for t in sorted(times):
        if last is None or t - last > pd.Timedelta(minutes=gap_min):
            out.append(t)
            last = t
    return out


def drop_signal(e, win_steps, decay_per_h, win_min, out):
    rm = e.rolling(win_steps + 1, min_periods=win_steps + 1).max()
    return rm - e - decay_per_h * (rm - out).clip(lower=0) * win_min / 60.0


def rebound_close(e, t0, rho, min_min, max_min):
    w = e[t0 : t0 + pd.Timedelta(minutes=max_min)].dropna()
    if len(w) < 2:
        return float(max_min)
    mins = (w.index - t0).total_seconds().values / 60.0
    rise = w.values - np.minimum.accumulate(w.values)
    hit = np.where((rise >= rho) & (mins >= min_min))[0]
    return float(mins[hit[0]]) if len(hit) else float(max_min)


def stall_close(e, t0, stall_min, min_min, max_min):
    w = e[t0 : t0 + pd.Timedelta(minutes=max_min)].dropna()
    if len(w) < 2:
        return float(max_min)
    mins = (w.index - t0).total_seconds().values / 60.0
    run = np.minimum.accumulate(w.values)
    last = np.maximum.accumulate(np.where(np.r_[True, run[1:] < run[:-1] - 1e-9], mins, -np.inf))
    hit = np.where((mins - last >= stall_min) & (mins >= min_min))[0]
    return float(mins[hit[0]]) if len(hit) else float(max_min)


class Truth:
    def __init__(self, plant):
        c = plant.cfg
        self.cfg = c
        idx = pd.date_range(stamp(c["truth_from"]).floor("1min"), plant.index[-1], freq="1min")
        self.g = {}
        for room, cols in plant.sens.items():
            d = pd.DataFrame({k: v.resample("1min").mean().reindex(idx).interpolate(limit=10) for k, v in cols.items()})
            d["ah"] = abs_humidity(d.temp, d.rh)
            self.g[room] = d

    def crit(self, room, dT, dAH, dCO2, co2pre):
        l = self.cfg["label"]
        co2 = np.where(np.isnan(dCO2), False, (dCO2 >= l["co2_drop"]) & (dCO2 >= l["co2_frac"] * np.maximum(co2pre - l["co2_outdoor"], 1.0)))
        t5 = dT >= l["drop_k"]
        corr = (dT >= l["drop_k"] / 2) & ((dAH >= l["ah_drop"]) | co2)
        return t5, corr

    def at(self, room, t0):
        l = self.cfg["label"]
        d = self.g[room]
        pre, post = d[t0 - pd.Timedelta(minutes=l["pre_min"]) : t0], d[t0 : t0 + pd.Timedelta(minutes=l["post_min"])]
        m = {"dT": pre.temp.max() - post.temp.min(), "dAH": pre.ah.max() - post.ah.min()}
        has = "co2" in d
        m["dCO2"] = pre.co2.max() - post.co2.min() if has else np.nan
        m["co2pre"] = pre.co2.max() if has else np.nan
        t5, corr = self.crit(room, np.array(m["dT"]), np.array(m["dAH"]), np.array(m["dCO2"]), np.array(m["co2pre"]))
        base = d.temp[t0 - pd.Timedelta(minutes=2) : t0].mean()
        m["dT_after"] = base - post.temp.min()
        m["valid"] = bool(np.isfinite(m["dT"]) and pre.temp.notna().sum() > 3 and post.temp.notna().sum() > 3)
        m["by_temp"], m["by_corr"] = bool(t5), bool(corr)
        m["true"] = m["valid"] and (m["by_temp"] or m["by_corr"])
        a5 = m["dT_after"] >= l["drop_k"]
        a_c = (m["dT_after"] >= l["drop_k"] / 2) and bool(corr)
        m["true_after_only"] = bool(m["valid"] and (a5 or a_c))
        return m

    def flags(self, room, index):
        l = self.cfg["label"]
        d = self.g[room]
        n = l["pre_min"] + 1
        dT = d.temp.rolling(n, min_periods=n).max() - d.temp
        dAH = d.ah.rolling(n, min_periods=n).max() - d.ah
        if "co2" in d:
            dC, cp = d.co2.rolling(n, min_periods=n).max() - d.co2, d.co2.rolling(n, min_periods=n).max()
        else:
            dC, cp = pd.Series(np.nan, index=d.index), pd.Series(np.nan, index=d.index)
        t5, corr = self.crit(room, dT.values, dAH.values, dC.values, cp.values)
        f = pd.Series(t5 | corr, index=d.index).reindex(index, fill_value=False)
        return f & dT.reindex(index).notna()

    def episodes(self, flags):
        gap = pd.Timedelta(minutes=self.cfg["rule"]["truth_gap_min"])
        eps = []
        for t in flags.index[flags.values]:
            if eps and t - eps[-1][1] <= gap:
                eps[-1][1] = t
            else:
                eps.append([t, t])
        return eps

    def close_minutes(self, room, t0):
        c = self.cfg["close"]
        d = self.g[room].temp.rolling(3, min_periods=1, center=True).mean()
        return rebound_close(d, t0, c["truth_rebound"], c["min_min"], c["max_min"])


def to_ms(index):
    idx = pd.DatetimeIndex(index)
    idx = idx.tz_localize("UTC") if idx.tz is None else idx
    return ((idx - pd.Timestamp("1970-01-01", tz="UTC")) // pd.Timedelta(milliseconds=1)).astype(np.int64).values


def from_ms(x):
    return pd.Timestamp(int(x), unit="ms", tz="UTC")


MIN_MS = 60_000


def mins(m):
    return int(m * MIN_MS)


class Drop1k:
    def __init__(self, cfg, room):
        self.cfg = cfg["drop1k"]
        self.room = room
        self.ts, self.v = [], []
        self.floor = -(1 << 62)
        self.since = None
        self.last_open = None

    def close_after(self):
        return self.cfg["close_min"].get(self.room, self.cfg["close_default_min"])

    def push(self, ts, value):
        self.ts.append(ts)
        self.v.append(value)

    def reset(self, ts):
        self.ts, self.v = [], []
        self.floor = ts - 1

    def at(self, ms, max_age):
        i = bisect.bisect_right(self.ts, ms) - 1
        return (self.ts[i], self.v[i]) if i >= 0 and self.ts[i] > self.floor and ms - self.ts[i] <= max_age else None

    def within(self, start, now, max_age):
        base = self.at(start, max_age)
        lo, hi = bisect.bisect_left(self.ts, start), bisect.bisect_right(self.ts, now)
        real = ([base] if base else []) + list(zip(self.ts[lo:hi], self.v[lo:hi]))
        cut = next((i for i in range(len(real) - 1, 0, -1) if real[i][0] - real[i - 1][0] > max_age), 0)
        return [x[1] for x in real[cut:]]

    def step(self, now, out):
        c = self.cfg
        if not math.isfinite(out):
            return None
        if self.since is not None:
            if now - self.since >= mins(self.close_after()):
                opened, self.since = self.since, None
                return {"state": "close", "ts": now, "open_minutes": (now - opened) / MIN_MS}
            return None
        if self.last_open is not None and now - self.last_open <= mins(c["refractory_min"]):
            return None
        recent = self.within(now - mins(c["lookback_min"]), now, mins(c["carry_min"]))
        if not recent or self.at(now, mins(c["fresh_min"])) is None:
            return None
        top = max(recent)
        drop = top - recent[-1] - c["decay_per_h_k"] * max(top - out, 0.0) * c["lookback_min"] / 60.0
        if drop >= c["drop_k"]:
            self.since = self.last_open = now
            return {"state": "open", "ts": now, "drop_k": drop}
        return None


def f1(tp, fp, fn):
    return 2 * tp / max(2 * tp + fp + fn, 1)


class Study:
    def __init__(self, cfg):
        self.cfg = cfg
        self.lake = Lake(cfg)
        self.plant = Plant(cfg, self.lake)
        self.plant.build()
        self.S = self.plant.samples()
        self.ev_all = self.lake.events()
        self.ev = self.ev_all[self.ev_all.ts >= stamp(cfg["events_from"])]
        self.bad = excluded_by_windows(self.S, self.ev_all, cfg)
        self.est = Estimator(cfg)
        self.truth = Truth(self.plant)
        self.heads = self.plant.heads
        self.full_index = pd.date_range(stamp(cfg["events_from"]), self.S.index.max(), freq=f"{cfg['step_min']}min")
        self.sensor_rooms = self.plant.sensor_rooms

    def fit_estimates(self):
        S, E = self.S, self.est
        ok = E.usable(S, self.bad) & S.air.notna().values & S.room.isin(self.sensor_rooms).values
        full = self.full = E.fit(S, ok, "ridge")
        self.lo, self.glob = {}, {}
        for h in self.heads:
            sub = S[S["head"] == h]
            valid = sub[FEATURES + ["trv"]].notna().all(axis=1).values
            m = ok & (S["head"].values != h)
            self.lo[h] = pd.Series(np.where(valid, E.estimate(E.fit(S, m, "ridge"), sub), np.nan), index=sub.index)
            self.glob[h] = pd.Series(np.where(valid, E.estimate(full, sub), np.nan), index=sub.index)

    def part_a(self):
        out = {}
        S, E = self.S, self.est
        for sc, keys in (("room", ["room", "head"]), ("head", ["head"])):
            est, ok = E.cross(S, self.bad, sc)
            t = E.score(S, est, ok, keys)
            out[sc] = t
        wins = {}
        for k in ("room", "head"):
            p = out[k][out[k].group == "all"].set_index("model")
            wins[k] = float(1 - p.loc["xgb", "mae"] / p.loc["ridge", "mae"])
        out["xgb_vs_ridge_mae_gain"] = wins
        out["xgb_wins"] = bool(min(wins.values()) > self.cfg["xgb_win_margin"])
        return out

    def room_series(self, room, source):
        parts = []
        for h in self.heads:
            sub = self.S[(self.S["head"] == h) & (self.S.room == room)]
            if not len(sub):
                continue
            v = sub.trv if source == "raw" else (self.lo[h] if source == "lo" else self.glob[h]).reindex(sub.index)
            parts.append(v.where(~sub["drop"]))
        s = pd.concat(parts).sort_index() if parts else pd.Series(dtype=float)
        return s.reindex(self.full_index)

    def out_series(self):
        o = self.S[self.S["head"] == self.heads[0]].out
        return o.reindex(self.full_index).ffill()

    def coverage(self, room, est):
        step = self.cfg["step_min"]
        t = self.truth.g[room].temp.resample(f"{step}min", label="right", closed="right").mean().reindex(self.full_index)
        return est.notna() & t.notna()

    def head_at(self, room, t):
        return self.plant.head_of(room, t)

    def fires(self, est, theta, out):
        r = self.cfg["rule"]
        n = r["win_min"] // self.cfg["step_min"]
        sig = drop_signal(est, n, r["decay_per_h_k"], r["win_min"], out)
        return list(sig.index[(sig >= theta).values])

    def label_events(self):
        rows = []
        o = self.ev[(self.ev.kind == "window_open") & self.ev.room.isin(self.sensor_rooms)]
        for _, e in o.iterrows():
            t0 = e.ts.floor("1min")
            m = self.truth.at(e.room, t0)
            h = self.head_at(e.room, t0)
            m.update({"room": e.room, "ts": e.ts, "head": h, "burst": self.burst_at(h, e.ts), "dropped": bool(self.plant.dropped(pd.DatetimeIndex([e.ts]))[0])})
            rows.append(m)
        return pd.DataFrame(rows)

    def burst_at(self, head, t):
        sub = self.S[self.S["head"] == head]
        i = sub.index.searchsorted(t, side="right") - 1
        return bool(i >= 0 and t - sub.index[i] <= pd.Timedelta(minutes=30) and sub.burst_max.iloc[i] >= self.cfg["burst"]["demand"])

    def null_rates(self, lab):
        l = self.cfg["label"]
        rng = np.random.default_rng(l["null_seed"])
        res = {}
        for room in self.sensor_rooms:
            al = lab[lab.room == room].ts.values
            lo, hi = self.full_index[0], self.full_index[-1] - pd.Timedelta(minutes=l["post_min"])
            ts = [lo + pd.Timedelta(minutes=int(x)) for x in rng.integers(0, int((hi - lo).total_seconds() // 60), l["null_samples"])]
            ts = [t for t in ts if not len(al) or np.abs((al - t.to_datetime64()).astype("timedelta64[m]").astype(float)).min() > l["null_exclude_min"]]
            m = pd.DataFrame([self.truth.at(room, t) for t in ts])
            m = m[m.valid]
            res[room] = {"n": len(m), "true_rate": float(m.true.mean()), "temp_rate": float(m.by_temp.mean()), "after_only_true_rate": float(m.true_after_only.mean())}
        return res

    def part_b(self, lab):
        v = lab[lab.valid & ~lab.dropped]
        rows = []
        for room, g in [("all", v)] + list(v.groupby("room")):
            fa, fa2 = g[~g.true], g[~g.true_after_only]
            rows.append({"room": room, "alarms": len(g), "true": int(g.true.sum()), "false": len(fa), "false_alarm_rate": len(fa) / max(len(g), 1), "false_after_burst": int(fa.burst.sum()), "false_after_burst_frac": float(fa.burst.mean()) if len(fa) else np.nan, "true_after_burst_frac": float(g[g.true].burst.mean()) if g.true.any() else np.nan, "temp_only_true": int(g.by_temp.sum()), "borderline_0.25_0.5": int(((g.dT >= 0.25) & (g.dT < 0.5)).sum()), "strict_after_only_false": len(fa2), "strict_after_only_false_rate": len(fa2) / max(len(g), 1), "strict_false_after_burst_frac": float(fa2.burst.mean()) if len(fa2) else np.nan})
        return pd.DataFrame(rows)

    def counts(self, room, alarms, eps, cov):
        c = self.cfg["rule"]["match_min"]
        lo, hi = pd.Timedelta(minutes=-c[0]), pd.Timedelta(minutes=c[1])
        per = {}
        for t in alarms:
            if not cov.get(t, False):
                continue
            h = self.head_at(room, t)
            d = per.setdefault(h, {"n": 0, "tp": 0, "ep": 0, "det": 0})
            d["n"] += 1
            d["tp"] += any(a - lo <= t <= b + hi for a, b in eps)
        for a, b in eps:
            h = self.head_at(room, a)
            d = per.setdefault(h, {"n": 0, "tp": 0, "ep": 0, "det": 0})
            d["ep"] += 1
            d["det"] += any(a - lo <= t <= b + hi and cov.get(t, False) for t in alarms)
        return per

    def part_c(self, lab):
        r = self.cfg["rule"]
        out = self.out_series()
        self.cov, self.eps, self.series = {}, {}, {}
        for room in self.sensor_rooms:
            for src in ("raw", "lo"):
                self.series[room, src] = self.room_series(room, src)
            cov = self.coverage(room, self.series[room, "lo"])
            self.cov[room] = cov
            self.eps[room] = self.truth.episodes(self.truth.flags(room, self.full_index) & cov)
        live = {room: list(self.ev[(self.ev.kind == "window_open") & (self.ev.room == room)].ts) for room in self.sensor_rooms}
        grid = {}
        table = []
        for src in ("raw", "lo"):
            for th in r["grid_drop"]:
                tot = {}
                for room in self.sensor_rooms:
                    al = dedupe(self.fires(self.series[room, src].where(self.cov[room]), th, out), r["refractory_min"])
                    for h, d in self.counts(room, al, self.eps[room], self.cov[room]).items():
                        t = tot.setdefault(h, {"n": 0, "tp": 0, "ep": 0, "det": 0})
                        for k in t:
                            t[k] += d[k]
                grid[src, th] = tot
        liveq = {}
        for room in self.sensor_rooms:
            al = [t.ceil("5min") for t in live[room]]
            for h, d in self.counts(room, al, self.eps[room], self.cov[room]).items():
                t = liveq.setdefault(h, {"n": 0, "tp": 0, "ep": 0, "det": 0})
                for k in t:
                    t[k] += d[k]
        self.grid, self.liveq = grid, liveq
        res = []
        pick = {}
        for src in ("raw", "lo"):
            tp = fp = fn = 0
            for h in self.heads:
                if not any(h in grid[src, th] for th in r["grid_drop"]):
                    continue
                def score(th, hs):
                    t = [grid[src, th].get(x, {"n": 0, "tp": 0, "ep": 0, "det": 0}) for x in hs]
                    a, b, c_, d_ = (sum(z[k] for z in t) for k in ("tp", "n", "ep", "det"))
                    return f1(a, b - a, c_ - d_)
                train = [x for x in self.heads if x != h]
                best = max(r["grid_drop"], key=lambda th: score(th, train))
                pick[src, h] = best
                d = grid[src, best].get(h, {"n": 0, "tp": 0, "ep": 0, "det": 0})
                tp += d["tp"]
                fp += d["n"] - d["tp"]
                fn += d["ep"] - d["det"]
                res.append({"rule": src, "head": h, "theta": best, "alarms": d["n"], "tp_alarms": d["tp"], "episodes": d["ep"], "detected": d["det"]})
            res.append({"rule": src, "head": "pooled", "theta": np.nan, "alarms": tp + fp, "tp_alarms": tp, "episodes": sum(x["episodes"] for x in res if x["rule"] == src and x["head"] != "pooled"), "detected": sum(x["detected"] for x in res if x["rule"] == src and x["head"] != "pooled")})
        d = {"n": 0, "tp": 0, "ep": 0, "det": 0}
        for h, v in liveq.items():
            for k in d:
                d[k] += v[k]
        res.append({"rule": "live", "head": "pooled", "theta": np.nan, "alarms": d["n"], "tp_alarms": d["tp"], "episodes": d["ep"], "detected": d["det"]})
        t = pd.DataFrame(res)
        t["precision"] = t.tp_alarms / t.alarms.clip(lower=1)
        t["recall"] = t.detected / t.episodes.clip(lower=1)
        self.pick = pick
        flt = []
        valid = lab[lab.valid & ~lab.dropped]
        for src, hi in [(s_, h_) for s_ in ("raw", "lo") for h_ in (r["match_min"][1], 0)]:
            kept = []
            for _, e in valid.iterrows():
                th = pick.get((src, e["head"]), np.median(r["grid_drop"]))
                fr = self.fires(self.series[e.room, src].where(self.cov[e.room]), th, out)
                t0 = e.ts
                kept.append(any(t0 + pd.Timedelta(minutes=r["match_min"][0]) <= f <= t0 + pd.Timedelta(minutes=hi) for f in fr))
            k = np.array(kept)
            tr = valid.true.values
            flt.append({"rule": src, "match_hi_min": hi, "kept": int(k.sum()), "kept_true": int((k & tr).sum()), "true_total": int(tr.sum()), "precision": float((k & tr).sum() / max(k.sum(), 1)), "recall": float((k & tr).sum() / max(tr.sum(), 1))})
        flt.append({"rule": "live", "match_hi_min": np.nan, "kept": len(valid), "kept_true": int(valid.true.sum()), "true_total": int(valid.true.sum()), "precision": float(valid.true.mean()), "recall": 1.0})
        return t, pd.DataFrame(flt)

    def part_d(self, lab):
        c = self.cfg["close"]
        v = lab[lab.valid & ~lab.dropped & lab.true].copy()
        v["truth"] = [self.truth.close_minutes(r.room, r.ts.floor("1min")) for r in v.itertuples()]
        off = np.array([(x.ceil("5min") - x.floor("1min")).total_seconds() / 60.0 for x in v.ts])
        res = {}
        for src in ("raw", "lo"):
            for rho in c["grid_rebound"]:
                v[f"{src}_{rho}"] = [rebound_close(self.series[r.room, src].where(self.cov[r.room]), r.ts.ceil("5min"), rho, c["min_min"], c["max_min"]) for r in v.itertuples()] + off
        for src in ("raw", "lo"):
            for n in c["grid_stall"]:
                v[f"{src}_s{n}"] = [stall_close(self.series[r.room, src].where(self.cov[r.room]), r.ts.ceil("5min"), n, c["min_min"], c["max_min"]) for r in v.itertuples()] + off
        rows = []
        tol = 5.0
        def stat(name, pred, truth, room="all"):
            e = pred - truth
            return {"rule": name, "room": room, "n": len(e), "cost_early_x2": float(np.where(e < 0, -2 * e, e).mean()), "mae_min": float(np.abs(e).mean()), "median_err_min": float(np.median(e)), "early_gt5": float((e < -tol).mean()), "late_gt5": float((e > tol).mean()), "within5": float((np.abs(e) <= tol).mean())}
        rooms = [("all", np.ones(len(v), bool))] + [(x, (v.room == x).values) for x in sorted(v.room.unique())]
        for tmo in c["grid_timeout"]:
            for room, m in rooms:
                rows.append(stat(f"timeout{tmo}", np.full(m.sum(), float(tmo)), v.truth.values[m], room))
        for kind, grid, pre in (("rebound", c["grid_rebound"], ""), ("stall", c["grid_stall"], "s")):
            for src in ("raw", "lo"):
                pred = np.zeros(len(v))
                for h in self.heads:
                    m = (v["head"] == h).values
                    if not m.any():
                        continue
                    tr = ~m
                    best = min(grid, key=lambda g: np.abs(v[f"{src}_{pre}{g}"].values[tr] - v.truth.values[tr]).mean() if tr.any() else 0.0)
                    pred[m] = v[f"{src}_{pre}{best}"].values[m]
                for room, m in rooms:
                    rows.append(stat(f"{kind}_" + ("trv" if src == "raw" else "est"), pred[m], v.truth.values[m], room))
        t = pd.DataFrame(rows)
        info = {"episodes": len(v), "truth_median_min": float(v.truth.median()), "truth_mean_min": float(v.truth.mean()), "truth_gt20": float((v.truth > c["timeout_min"]).mean()), "truth_gt25": float((v.truth > c["timeout_min"] + tol).mean()), "truth_censored_at_max": float((v.truth >= c["max_min"]).mean()), "truth_quantiles": v.truth.quantile([0.1, 0.25, 0.5, 0.75, 0.9]).round(1).to_dict()}
        cl = self.ev[self.ev.kind == "window_close"]
        op = self.ev[self.ev.kind == "window_open"]
        ch = {}
        for room, g in op.groupby("room"):
            cs = cl[cl.room == room].ts.values
            n = sum(1 for t0 in g.ts.values if len(cs) and ((t0 - cs[cs <= t0]).max() if (cs <= t0).any() else pd.Timedelta(days=9)) <= pd.Timedelta(minutes=c["reopen_gap_min"]))
            ch[room] = {"opens": len(g), "within_60min_of_previous_close": int(n)}
        info["chained_reopens"] = ch
        info["close_reasons"] = {k: int(x) for k, x in pd.Series([json.loads(d).get("reason") for d in cl.detail]).value_counts().items()}
        return t, info, v

    def part_c_rooms(self):
        r = self.cfg["rule"]
        out = self.out_series()
        th = {"est_tuned": float(np.median([x for (src, h), x in self.pick.items() if src == "lo"])), "est_0.5": 0.5, "trv_tuned": float(np.median([x for (src, h), x in self.pick.items() if src == "raw"]))}
        res = {}
        for room in ("wohnzimmer", "bad"):
            est = self.room_series(room, "glob")
            raw = self.room_series(room, "raw")
            cov = est.notna()
            days = float(cov.sum() * self.cfg["step_min"] / 1440.0)
            live = [t for t in self.ev[(self.ev.kind == "window_open") & (self.ev.room == room)].ts if cov.get(t.ceil("5min"), False)]
            d = {"days": days, "live_alarms": len(live), "live_per_day": len(live) / days}
            for name, t in th.items():
                series = raw.where(cov) if name.startswith("trv") else est
                fr = self.fires(series, t, out)
                kept = [x for x in live if any(x + pd.Timedelta(minutes=r["match_min"][0]) <= f <= x + pd.Timedelta(minutes=r["match_min"][1]) for f in fr)]
                d[name] = {"theta": t, "alarms_per_day": len(dedupe(fr, r["refractory_min"])) / days, "live_kept": len(kept), "live_kept_per_day": len(kept) / days}
            res[room] = d
        return res

    def part_e(self):
        w = self.cfg["wohn"]
        a, b = stamp(w["from"]), stamp(w["to"])
        sub = self.S[(self.S.room == "wohnzimmer") & (self.S.index >= a) & (self.S.index <= b)]
        h = int(sub["head"].iloc[0])
        d = pd.DataFrame({"trv": sub.trv, "est_glob": self.glob[h].reindex(sub.index), "est_loho": self.lo[h].reindex(sub.index), "demand": sub.dem, "ed30": sub.ed30, "setpoint": sub.sp, "outdoor": sub.out})
        d["diff_glob"] = d.trv - d.est_glob
        d["diff_loho"] = d.trv - d.est_loho
        burst = sub.burst_max >= self.cfg["burst"]["demand"]
        s = {"head": h, "n": len(d), "mean_trv": float(d.trv.mean()), "mean_est_glob": float(d.est_glob.mean()), "mean_est_loho": float(d.est_loho.mean()), "mean_diff_glob": float(d.diff_glob.mean()), "max_diff_glob": float(d.diff_glob.max()), "min_diff_glob": float(d.diff_glob.min()), "mean_diff_loho": float(d.diff_loho.mean()), "max_diff_loho": float(d.diff_loho.max()), "burst_share": float(burst.mean()), "mean_diff_glob_burst": float(d.diff_glob[burst].mean()) if burst.any() else np.nan, "mean_diff_glob_noburst": float(d.diff_glob[~burst].mean()) if (~burst).any() else np.nan}
        ev = self.ev[(self.ev.room == "wohnzimmer") & (self.ev.ts >= a) & (self.ev.ts <= b) & self.ev.kind.isin(["window_open", "window_close"])][["ts", "kind"]]
        z = np.abs((np.nan_to_num(sub[FEATURES].values) - self.full.mu) / self.full.sd)
        s["max_abs_z"] = {f: float(v) for f, v in zip(FEATURES, z.max(0))}
        s["extrapolation_dominated"] = bool((z.max(0) > 3).any())
        s["window_events"] = [f"{t:%H:%M} {k}" for t, k in zip(ev.ts, ev.kind)]
        return s, d[d.index.minute % 30 == 0].round(2)


class Drop1kStudy:
    def __init__(self, st):
        self.st, self.cfg = st, st.cfg
        self.d = st.cfg["drop1k"]
        a = st.lake.attrs()
        a = a[a.attribute == 0]
        v = np.where(a.v_i64.notna(), a.v_i64, a.v_f64) / 100.0
        lo, hi = self.d["temp_valid"]
        a = a.assign(v=v)
        a = a[(a.v >= lo) & (a.v <= hi) & a.node.isin(st.plant.heads)]
        self.raw = a
        self.data_end = a.ts.max()
        w = st.lake.weather()
        self.wx_ts, self.wx_v = to_ms(w.index), w.values.astype(float)
        self.swaps = to_ms(pd.DatetimeIndex(st.plant.swaps))

    def outdoor(self, now):
        i = bisect.bisect_right(self.wx_ts, now) - 1
        return float(self.wx_v[i]) if i >= 0 and now - self.wx_ts[i] <= mins(self.d["weather_max_age_min"]) else float("nan")

    def room_samples(self, room):
        out = []
        for head, g in self.raw.groupby("node"):
            ts = pd.DatetimeIndex(g.ts)
            m = self.st.plant.rooms_for(int(head), ts) == room
            out += list(zip(to_ms(ts[m]), g.v.values[m]))
        return sorted(out)

    def replay(self, room, t0, t1):
        det = Drop1k(self.cfg, room)
        items = sorted([(x, 0, None) for x in self.swaps] + [(t, 1, v) for t, v in self.room_samples(room)], key=lambda z: (z[0], z[1]))
        k, events = 0, []
        for now in range(t0, t1 + 1, MIN_MS):
            while k < len(items) and items[k][0] <= now:
                if items[k][1] == 0:
                    det.reset(items[k][0])
                else:
                    det.push(items[k][0], items[k][2])
                k += 1
            e = det.step(now, self.outdoor(now))
            if e:
                events.append(e)
        return events

    def alarms(self, t0, t1):
        res = {}
        for room in self.st.sensor_rooms:
            ev = self.replay(room, to_ms([t0])[0], to_ms([t1])[0])
            res[room] = ev
        return res

    def own_cov(self, room, index):
        step = self.cfg["step_min"]
        t = self.st.truth.g[room].temp.resample(f"{step}min", label="right", closed="right").mean().reindex(index)
        return t.notna() & ~self.st.plant.dropped(index)

    def tally(self, rooms_alarms, cov, index):
        rows, tot = {}, {"n": 0, "tp": 0, "ep": 0, "det": 0}
        days = 0.0
        for room in self.st.sensor_rooms:
            eps = self.st.truth.episodes(self.st.truth.flags(room, index) & cov[room])
            c = {"n": 0, "tp": 0, "ep": 0, "det": 0}
            for d in self.st.counts(room, rooms_alarms[room], eps, cov[room]).values():
                for key in c:
                    c[key] += d[key]
            d_ = float(cov[room].sum() * self.cfg["step_min"] / 1440.0)
            rows[room] = {**c, "days": d_}
            for key in tot:
                tot[key] += c[key]
            days += d_
        rows["pooled"] = {**tot, "days": days}
        return pd.DataFrame([{"room": r, **v, "precision": v["tp"] / max(v["n"], 1), "recall": v["det"] / max(v["ep"], 1), "alarms_per_day": v["n"] / max(v["days"], 1e-9)} for r, v in rows.items()])

    def durations(self, ev, cov):
        rows = []
        step = self.cfg["step_min"]
        m = self.cfg["rule"]["match_min"]
        for room in self.st.sensor_rooms:
            eps = self.st.truth.episodes(self.st.truth.flags(room, self.st.full_index) & cov[room])
            for e in ev[room]:
                if e["state"] != "open":
                    continue
                t = from_ms(e["ts"])
                t5 = t.ceil(f"{step}min")
                if not cov[room].get(t5, False) or not any(a - pd.Timedelta(minutes=-m[0]) <= t5 <= b + pd.Timedelta(minutes=m[1]) for a, b in eps):
                    continue
                rows.append({"room": room, "ts": t, "truth": self.st.truth.close_minutes(room, t.floor("1min"))})
        c = self.cfg["close"]
        d = pd.DataFrame(rows)
        d["censored"] = (d.truth <= c["min_min"]) | (d.truth >= c["max_min"])
        return d

    def timeout_table(self, dur):
        return pd.concat([self.timeout_rows(dur, "all"), self.timeout_rows(dur[~dur.censored], "uncensored")], ignore_index=True)

    def timeout_rows(self, dur, variant):
        rows = []
        grid = self.d["timeout_grid"]
        for room in ["pooled"] + self.st.sensor_rooms:
            g = dur if room == "pooled" else dur[dur.room == room]
            for tmo in grid + ["live"]:
                if not len(g):
                    continue
                pred = np.array([self.d["close_min"].get(r, self.d["close_default_min"]) for r in g.room]) if tmo == "live" else np.full(len(g), float(tmo))
                e = pred - g.truth.values
                rows.append({"variant": variant, "room": room, "timeout": tmo if tmo != "live" else "heatd", "n": len(g), "cost_early_x2": float(np.where(e < 0, -2 * e, e).mean()), "mae_min": float(np.abs(e).mean()), "median_err_min": float(np.median(e)), "early_gt5": float((e < -5).mean()), "late_gt5": float((e > 5).mean()), "within5": float((np.abs(e) <= 5).mean())})
        return pd.DataFrame(rows)

    def verdict(self, tt, dur):
        d = self.d
        out = {}
        tt = tt[tt.variant == "uncensored"]
        for room in self.st.sensor_rooms:
            g = tt[(tt.room == room) & (tt.timeout != "heatd")]
            cur = tt[(tt.room == room) & (tt.timeout == "heatd")]
            dr = dur[dur.room == room]
            cens = {"episodes": int(len(dr)), "censored_dropped": int(dr.censored.sum()), "at_floor": int((dr.truth <= self.cfg["close"]["min_min"]).sum()), "at_cap": int((dr.truth >= self.cfg["close"]["max_min"]).sum())}
            if g.empty or int(g.n.iloc[0]) < d["min_episodes"]:
                out[room] = {**cens, "current": float(d["close_min"].get(room, d["close_default_min"])), "verdict": "unverifiable (truth floored/capped or too few uncensored episodes)"}
                continue
            best = g.loc[g.cost_early_x2.idxmin()]
            now = float(cur.iloc[0].timeout if False else d["close_min"].get(room, d["close_default_min"]))
            curcost = float(cur.cost_early_x2.iloc[0])
            keep = abs(float(best.timeout) - now) <= d["keep_dist_min"] or curcost <= d["keep_cost_ratio"] * float(best.cost_early_x2)
            out[room] = {"n": int(best.n), "current": now, "best_by_cost": float(best.timeout), "best_cost": float(best.cost_early_x2), "current_cost": curcost, "best_by_mae": float(g.loc[g.mae_min.idxmin()].timeout), **cens, "verdict": "confirm" if keep else "revise"}
        return out


def run_drop1k(cfg=CONFIG):
    out = cfg["out"]
    cr = cfg["drop1k"]["criteria"]
    pre = f"PRE-REGISTERED (written before computing): on sensor rooms pooled, parity set = trvair estimator coverage from {cfg['events_from']}: (1) drop1k replica precision >= {cr['precision_min']}; (2) drop1k recall >= live v3 recall; (3) |drop1k precision - trvair grid rule (TRV-only, LOHO-tuned) precision| <= {cr['parity_precision']}. Close timeouts: keep a room value if the cost-minimising grid value is within {cfg['drop1k']['keep_dist_min']} min or the current cost <= {cfg['drop1k']['keep_cost_ratio']} x the minimum; else revise."
    (out / "drop1k_criteria.txt").write_text(pre)
    print(pre)
    st = Study(cfg)
    st.fit_estimates()
    lab = st.label_events()
    c, _ = st.part_c(lab)
    ds = Drop1kStudy(st)
    t_end = pd.Timestamp(ds.data_end).floor("5min")
    idx_full = st.full_index
    first = stamp(cfg["events_from"])
    ev = ds.alarms(first - pd.Timedelta(minutes=cfg["drop1k"]["carry_min"] + 30), t_end)
    opens = {r: [from_ms(e["ts"]) for e in x if e["state"] == "open" and from_ms(e["ts"]) >= first] for r, x in ev.items()}
    al5 = {r: [t.ceil("5min") for t in x] for r, x in opens.items()}
    live = {r: [t.ceil("5min") for t in st.ev[(st.ev.kind == "window_open") & (st.ev.room == r)].ts] for r in st.sensor_rooms}
    ungated = {r: dedupe(live[r] + [t.ceil("5min") for t in st.ev[(st.ev.kind == "window_suppressed") & (st.ev.room == r) & (st.ev.detector == "v3")].ts], cfg["rule"]["refractory_min"]) for r in st.sensor_rooms}
    rule = cfg["rule"]
    out_s = st.out_series()
    grid = {r: dedupe(st.fires(st.series[r, "raw"].where(st.cov[r]), 1.0, out_s), rule["refractory_min"]) for r in st.sensor_rooms}
    tabs = []
    for name, a in (("drop1k_replica", al5), ("live_v3", live), ("live_v3_plus_suppressed_ungated", ungated), ("grid_raw_theta1.0", grid)):
        t = ds.tally(a, st.cov, idx_full)
        t.insert(0, "rule", name)
        t.insert(1, "set", "parity_cov")
        tabs.append(t)
    own = {r: ds.own_cov(r, idx_full) for r in st.sensor_rooms}
    t = ds.tally(al5, own, idx_full)
    t.insert(0, "rule", "drop1k_replica")
    t.insert(1, "set", "truth_cov_same_period")
    tabs.append(t)
    ext = pd.date_range(stamp(cfg["truth_from"]).ceil("5min"), t_end, freq="5min")
    evx = ds.alarms(stamp(cfg["truth_from"]) - pd.Timedelta(minutes=cfg["drop1k"]["carry_min"] + 30), t_end)
    alx = {r: [from_ms(e["ts"]).ceil("5min") for e in x if e["state"] == "open" and from_ms(e["ts"]) >= stamp(cfg["truth_from"])] for r, x in evx.items()}
    t = ds.tally(alx, {r: ds.own_cov(r, ext) for r in st.sensor_rooms}, ext)
    t.insert(0, "rule", "drop1k_replica")
    t.insert(1, "set", "truth_cov_from_truth_from")
    tabs.append(t)
    res_t = pd.concat(tabs, ignore_index=True)
    res_t.to_csv(out / "drop1k_scores.csv", index=False)
    dur = ds.durations(ev, st.cov)
    dur.to_csv(out / "drop1k_durations.csv", index=False)
    tt = ds.timeout_table(dur)
    tt.to_csv(out / "drop1k_timeouts.csv", index=False)
    pooled = lambda rule, set_: res_t[(res_t.rule == rule) & (res_t.set == set_) & (res_t.room == "pooled")].iloc[0]
    d1, lv, lu = pooled("drop1k_replica", "parity_cov"), pooled("live_v3", "parity_cov"), pooled("live_v3_plus_suppressed_ungated", "parity_cov")
    gr = c[(c.rule == "raw") & (c["head"] == "pooled")].iloc[0]
    checks = {
        "precision>=%.2f" % cr["precision_min"]: bool(d1.precision >= cr["precision_min"]),
        "recall>=live_gated(opens only; live has rearm/setpoint/away/manual gates, drop1k none)": bool(d1.recall >= lv.recall),
        "recall>=live_ungated(opens+v3 suppressed, like for like)": bool(d1.recall >= lu.recall),
        "parity_with_grid_raw_tuned<=%.2f" % cr["parity_precision"]: bool(abs(d1.precision - gr.precision) <= cr["parity_precision"]),
    }
    summary = {"data_end": str(ds.data_end), "drop1k": {"precision": float(d1.precision), "recall": float(d1.recall), "alarms": int(d1.n), "episodes": int(d1.ep)}, "live_v3": {"precision": float(lv.precision), "recall": float(lv.recall)}, "live_v3_ungated": {"precision": float(lu.precision), "recall": float(lu.recall)}, "grid_raw_tuned": {"precision": float(gr.precision), "recall": float(gr.recall)}, "criteria": checks, "all_pass": all(checks.values()), "close_verdict": ds.verdict(tt, dur), "durations_n": len(dur)}
    (out / "drop1k_results.json").write_text(json.dumps(summary, indent=1, default=str))
    pd.set_option("display.width", 250)
    print(res_t.round(3).to_string(index=False))
    print(c[c["head"] == "pooled"].round(3).to_string(index=False))
    print(tt.round(2).to_string(index=False))
    print(json.dumps(summary, indent=1, default=str))
    return summary


def run_shadow(cfg=CONFIG):
    out, sh = cfg["out"], cfg["shadow"]
    cr = sh["criteria"]
    pre = f"PRE-REGISTERED 2026-12-09 (before any shadow data was scored): live drop1k shadow vs live v3, sensor rooms pooled, from {sh['from']} UTC to data end, truth = own air sensor coverage. (0) >= {cr['min_episodes']} truth episodes pooled, else inconclusive; (1) parity: >= {cr['parity']} of live drop1k opens (all rooms) have a replica open within {sh['parity_min']} min and vice versa; (2) precision >= {cr['precision_min']}; (3) recall >= live v3 ungated recall (opens + v3 suppressed); (4) false alarms per room-day <= {cr['fa_per_room_day_max']} (user go-live bar)."
    (out / "shadow_criteria.txt").write_text(pre)
    print(pre)
    st = Study(cfg)
    ds = Drop1kStudy(st)
    t0, t_end = stamp(sh["from"]), pd.Timestamp(ds.data_end).floor("5min")
    idx = pd.date_range(t0.ceil("5min"), t_end, freq=f"{cfg['step_min']}min")
    ev = st.ev_all[st.ev_all.ts >= t0]
    det = [json.loads(x) for x in ev.detail]
    sh_ev = ev.assign(state=[d.get("state") for d in det], drop=[d.get("drop_k") for d in det])
    live_d1 = {r: list(sh_ev[(sh_ev.kind == "window_shadow_drop1k") & (sh_ev.state == "open") & (sh_ev.room == r)].ts) for r in st.plant.rooms}
    rep = {r: [from_ms(e["ts"]) for e in ds.replay(r, to_ms([t0])[0], to_ms([t_end])[0]) if e["state"] == "open"] for r in st.plant.rooms}
    tol = pd.Timedelta(minutes=sh["parity_min"])
    hit = lambda a, b: sum(any(abs(x - y) <= tol for y in b) for x in a)
    n_live, n_rep = sum(map(len, live_d1.values())), sum(map(len, rep.values()))
    par = {"live_opens": n_live, "replica_opens": n_rep, "live_matched": sum(hit(live_d1[r], rep[r]) for r in rep),"replica_matched": sum(hit(rep[r], live_d1[r]) for r in rep)}
    par["ok"] = bool(par["live_matched"] >= cr["parity"] * max(n_live, 1) and par["replica_matched"] >= cr["parity"] * max(n_rep, 1))
    cov = {r: ds.own_cov(r, idx) for r in st.sensor_rooms}
    c5 = lambda xs: [pd.Timestamp(t).ceil("5min") for t in xs]
    v3 = {r: c5(ev[(ev.kind == "window_open") & (ev.room == r)].ts) for r in st.sensor_rooms}
    ung = {r: dedupe(v3[r] + c5(ev[(ev.kind == "window_suppressed") & (ev.room == r) & (ev.detector == "v3")].ts), cfg["rule"]["refractory_min"]) for r in st.sensor_rooms}
    tabs = []
    for name, a in (("drop1k_live", {r: c5(live_d1[r]) for r in st.sensor_rooms}), ("drop1k_replica", {r: c5(rep[r]) for r in st.sensor_rooms}), ("live_v3", v3), ("live_v3_ungated", ung)):
        t = ds.tally(a, cov, idx)
        t.insert(0, "rule", name)
        t["fa_per_room_day"] = (t.n - t.tp) / t.days.clip(lower=1e-9)
        tabs.append(t)
    res = pd.concat(tabs, ignore_index=True)
    res.to_csv(out / "shadow_tally.csv", index=False)
    p = lambda rule: res[(res.rule == rule) & (res.room == "pooled")].iloc[0]
    d1, lu = p("drop1k_live"), p("live_v3_ungated")
    enough = bool(d1.ep >= cr["min_episodes"])
    checks = {"parity": par["ok"], "precision": bool(d1.precision >= cr["precision_min"]), "recall_vs_v3_ungated": bool(d1.recall >= lu.recall), "fa_per_room_day": bool(d1.fa_per_room_day <= cr["fa_per_room_day_max"])}
    summary = {"from": str(t0), "data_end": str(t_end), "days": float((t_end - t0) / pd.Timedelta(days=1)), "episodes": int(d1.ep), "parity": par, "criteria": checks, "verdict": ("pass" if all(checks.values()) else "fail") if enough else "inconclusive"}
    (out / "shadow_results.json").write_text(json.dumps(summary, indent=1, default=str))
    pd.set_option("display.width", 250)
    print(res.round(3).to_string(index=False))
    print(json.dumps(summary, indent=1, default=str))
    return summary


def run(cfg=CONFIG):
    st = Study(cfg)
    out = cfg["out"]
    st.fit_estimates()
    a = st.part_a()
    for k in ("room", "head"):
        a[k].to_csv(out / f"a_{k}.csv", index=False)
    lab = st.label_events()
    lab.to_csv(out / "b_labels.csv", index=False)
    b = st.part_b(lab)
    b.to_csv(out / "b_summary.csv", index=False)
    c, flt = st.part_c(lab)
    c.to_csv(out / "c_standalone.csv", index=False)
    pd.DataFrame([{"rule": k[0], "theta": k[1], "head": h, **v} for k, g in st.grid.items() for h, v in g.items()]).to_csv(out / "c_grid.csv", index=False)
    flt.to_csv(out / "c_filter.csv", index=False)
    crooms = st.part_c_rooms()
    d, dinfo, dv = st.part_d(lab)
    d.to_csv(out / "d_close.csv", index=False)
    dv.to_csv(out / "d_episodes.csv", index=False)
    e, etab = st.part_e()
    etab.to_csv(out / "e_wohnzimmer.csv")
    crit = {k: a[k][(a[k].model.isin(["ridge", "xgb", "offset"]))][["group", "model", "mae_gain", "bias_burst_gain", "abs_bias_burst_k", "met"]].to_dict("records") for k in ("room", "head")}
    res = {"xgb_wins": a["xgb_wins"], "xgb_vs_ridge_mae_gain": a["xgb_vs_ridge_mae_gain"], "criteria": crit, "null_rates": st.null_rates(lab), "c_rooms": crooms, "d": dinfo, "e": e, "thetas": {f"{k[0]}_{k[1]}": v for k, v in st.pick.items()}}
    (out / "results.json").write_text(json.dumps(res, indent=1, default=str))
    pd.set_option("display.width", 250)
    for name, t in (("A room-held-out", a["room"]), ("A head-held-out", a["head"]), ("B", b), ("C standalone", c), ("C filter", flt), ("D", d), ("E", etab)):
        print(name)
        print(t.round(3).to_string(index=name == "E"))
    print(json.dumps(res, indent=1, default=str))
    return res


if __name__ == "__main__":
    {"drop1k": run_drop1k, "shadow": run_shadow}.get(sys.argv[1] if sys.argv[1:] else "", run)()
