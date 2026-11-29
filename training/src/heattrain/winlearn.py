import csv
import json
import sys
from zoneinfo import ZoneInfo
from datetime import datetime, timedelta
from pathlib import Path

import numpy as np
from sklearn.ensemble import HistGradientBoostingClassifier
from sklearn.linear_model import LogisticRegression
from sklearn.pipeline import make_pipeline
from sklearn.preprocessing import StandardScaler
from sklearn.impute import SimpleImputer

from heattrain.winbench import CONFIG as BENCH, MIN, Dump, Episodes, Scorer, merge, stamp, utc_ms

CONFIG = {
    "bench": None,
    "work": None,
    "labels": None,
    "nodes": {"wohnzimmer": 5, "schlafzimmer": 6, "bad": 7, "kueche": 8},
    "air": {"schlafzimmer": 12, "kueche": 11},
    "neighbours": {"wohnzimmer": ["kueche", "bad", "schlafzimmer"], "schlafzimmer": ["wohnzimmer", "bad", "kueche"], "bad": ["wohnzimmer", "kueche", "schlafzimmer"], "kueche": ["wohnzimmer", "bad", "schlafzimmer"]},
    "slopes": [5, 10, 20, 40],
    "frost_max": 10.5,
    "pos_len_min": 12,
    "unlabelled_weight": 0.1,
    "absence_weight": 1.0,
    "label_weight": 3.0,
    "pos_weight": 30.0,
    "exclude_episodes": "v3_replay_nogate",
    "feature_sets": {
        "thermal": ["T", "sp", "gap", "v", "v10", "v30", "d5", "d10", "d20", "d40", "drop30", "spc30", "spc120", "sp_age", "To", "dTo", "nb_mean10", "nb_min10", "nb_down"],
        "cand": ["cand_age", "cand_drop"],
        "dyn": ["gap", "v", "v10", "v30", "d5", "d10", "d20", "d40", "drop30", "spc30", "spc120", "sp_age", "nb_mean10", "nb_min10", "nb_down", "cand_age", "cand_drop", "rel10", "house_min10", "nb_drop30"],
        "dynx": ["gap", "v", "v10", "v30", "d5", "d10", "d20", "d40", "drop30", "spc30", "spc120", "sp_age", "nb_mean10", "nb_min10", "nb_down", "cand_age", "cand_drop", "rel10", "house_min10", "nb_drop30", "ex10", "ex20", "ex40"],
        "dynl": ["gap", "v", "v10", "v30", "d5", "d10", "d20", "d40", "drop30", "spc30", "spc120", "sp_age", "nb_mean10", "nb_min10", "nb_down", "cand_age", "cand_drop", "rel10", "house_min10", "nb_drop30", "lead10", "lead20", "lead_drop"],
        "dynlite": ["d10", "d20", "drop30", "nb_min10", "nb_down", "cand_drop", "v10", "rel10"],
        "nb": ["rel10", "house_min10", "nb_drop30"],
        "air": ["aT", "ad5", "ad10", "ad20", "adrop30", "RH", "rh10", "co2", "co210", "co2drop"],
        "presence": ["home_age", "away_age"],
    },
    "models": {
        "lr": {"kind": "lr", "C": 0.3},
        "hgb": {"kind": "hgb", "max_depth": 3, "max_iter": 80, "learning_rate": 0.06, "min_samples_leaf": 40, "l2_regularization": 5.0},
    },
    "episode": {"hi": 0.1, "lo": 0.05, "sustain": 1, "debounce": 3, "hold": 10, "max_len": 120, "rearm": 0, "smooth": 1},
    "candidates": "v3_replay_nogate",
    "pos_weight": 30.0,
    "runs": [
        {"name": "learned_percell_thermal_lr", "model": "lr", "sets": ["thermal"], "candidates": None, "episode": {"hi": 0.5, "lo": 0.25, "sustain": 2, "rearm": 20}},
        {"name": "learned_cand_dyn_lr", "model": "lr", "sets": ["dyn"], "gate": False},
        {"name": "learned_cand_dyn_lr_heatd", "model": "lr", "sets": ["dyn"], "gate": True},
        {"name": "learned_cand_dyn_lr_c1_heatd", "model": "lr", "C": 1.0, "sets": ["dyn"], "gate": True, "episode": {"hi": 0.06, "lo": 0.03}},
        {"name": "learned_cand_dyn_hgb_heatd", "model": "hgb", "sets": ["dyn"], "gate": True, "episode": {"hi": 0.2, "lo": 0.1}},
    ],
    "reference": ["v3_replay_heatd", "v3_replay_nogate", "fusion_learned_replay_heatd", "fusion_physics_replay_heatd"],
}


def ffill(ts, vals, grid, stale_ms=None):
    ts, vals = np.asarray(ts), np.asarray(vals, float)
    idx = np.searchsorted(ts, grid, side="right") - 1
    out = np.where(idx >= 0, vals[np.clip(idx, 0, None)], np.nan)
    if stale_ms:
        out = np.where((idx >= 0) & (grid - ts[np.clip(idx, 0, None)] <= stale_ms), out, np.nan)
    return out


def lag(x, k):
    out = np.full_like(x, np.nan)
    out[k:] = x[:-k]
    return out


def roll(x, k, fn):
    from numpy.lib.stride_tricks import sliding_window_view
    pad = np.concatenate([np.full(k - 1, np.nan), x])
    return fn(sliding_window_view(pad, k), axis=1)


def age_since(flag, cap):
    out = np.full(len(flag), float(cap))
    last = None
    for i, f in enumerate(flag):
        if f:
            last = i if last is None or not flag[i - 1] else last
            out[i] = 0.0 if last == i else min(i - last, cap)
        elif last is not None:
            out[i] = cap
    return out


class Features:
    def __init__(self, cfg):
        self.cfg = cfg
        bench = cfg["bench"]
        self.bench = bench
        self.work = Path(bench["work"])
        self.dump = Dump(bench, None)
        self.truth = json.loads(Path(cfg["labels"] or self.work / "labels.json").read_text())
        self.lo, self.hi = self.truth["range"]
        self.pre = 60
        self.t0 = self.lo - self.pre * MIN
        self.grid = np.arange(self.t0, self.hi, MIN)
        self.rooms = bench["rooms"]

    def series(self):
        d = self.dump.dir
        trv = {}
        for r in csv.DictReader(open(d / "trv.csv")):
            if r["value"]:
                trv.setdefault((int(r["node"]), int(r["attribute"])), []).append((int(r["ms"]), float(r["value"])))
        air, seen = {}, set()
        for r in csv.DictReader(open(d / "air.csv")):
            key = (r["ms"], r["node"], r["cluster"])
            if key in seen:
                continue
            seen.add(key)
            air.setdefault((int(r["node"]), int(r["cluster"])), []).append((int(r["ms"]), float(r["value"])))
        wx = [(int(r["ms"]), float(r["temp_c"])) for r in csv.DictReader(open(d / "weather.csv")) if r["temp_c"]]
        return trv, air, wx

    def plan(self, sp):
        out = np.where(sp > self.cfg["frost_max"], sp, np.nan)
        idx = np.where(np.isnan(out), 0, np.arange(len(out)))
        return out[np.maximum.accumulate(idx)]

    def spans_flag(self, spans):
        out = np.zeros(len(self.grid), bool)
        for a, b in spans:
            out[max(0, (a - self.t0) // MIN): max(0, (b - self.t0) // MIN)] = True
        return out

    def build(self):
        cfg = self.cfg
        trv, air, wx = self.series()
        g = self.grid
        stale = 3 * 3600_000
        base = {}
        for room, node in cfg["nodes"].items():
            cols = {}
            for name, attr, scale in (("T", 0, 100.0), ("sp", 18, 100.0), ("v", 8, 1.0)):
                ts, vs = zip(*trv[(node, attr)])
                cols[name] = ffill(ts, vs, g, stale) / scale
            base[room] = cols
        ts, vs = zip(*wx)
        to = ffill(ts, vs, g, 4 * 3600_000)
        feats = {}
        slope = lambda x, k: (x - lag(x, k)) * 60.0 / k
        for room, c in base.items():
            T, sp, v = c["T"], self.plan(c["sp"]), np.where(c["sp"] > cfg["frost_max"], c["v"], np.nan)
            f = {"T": T, "sp": sp, "gap": sp - T, "v": v, "v10": roll(v, 10, np.nanmean), "v30": roll(v, 30, np.nanmax)}
            for k in cfg["slopes"]:
                f[f"d{k}"] = slope(T, k)
            f["drop30"] = roll(T, 30, np.nanmax) - T
            f["spc30"], f["spc120"] = sp - lag(sp, 30), sp - lag(sp, 120)
            chg = np.concatenate([[False], np.abs(np.diff(sp)) > 0.01])
            idx = np.where(chg, np.arange(len(sp)), -10**9)
            f["sp_age"] = np.minimum(np.arange(len(sp)) - np.maximum.accumulate(idx), 240.0)
            f["To"], f["dTo"] = to, T - to
            f["ex10"], f["ex20"] = f["d10"] / np.maximum(T - to, 2.0), f["d20"] / np.maximum(T - to, 2.0)
            f["ex40"] = f["d40"] / np.maximum(T - to, 2.0)
            feats[room] = f
        for room, f in feats.items():
            nb = np.array([feats[o]["d10"] for o in cfg["neighbours"][room]])
            f["nb_mean10"], f["nb_min10"], f["nb_down"] = np.nanmean(nb, axis=0), np.nanmin(nb, axis=0), np.nansum(nb < -0.5, axis=0).astype(float)
        for room, f in feats.items():
            others = [feats[o] for o in cfg["neighbours"][room]]
            f["rel10"] = f["d10"] - f["nb_mean10"]
            f["house_min10"] = np.nanmin(np.array([x["d10"] for x in others] + [f["d10"]]), axis=0)
            f["nb_drop30"] = np.nanmax(np.array([x["drop30"] for x in others]), axis=0)
            f["lead10"] = f["d10"] - np.nanmin(np.array([x["d10"] for x in others]), axis=0)
            f["lead20"] = f["d20"] - np.nanmin(np.array([x["d20"] for x in others]), axis=0)
            f["lead_drop"] = f["drop30"] - f["nb_drop30"]
        for room, node in cfg["air"].items():
            f = feats[room]
            got = {cl: air.get((node, cl)) for cl in (1026, 1029, 1037)}
            at = ffill(*zip(*got[1026]), g, 600_000) / 100.0
            f["aT"] = at
            for k in (5, 10, 20):
                f[f"ad{k}"] = slope(at, k)
            f["adrop30"] = roll(at, 30, np.nanmax) - at
            rh = ffill(*zip(*got[1029]), g, 600_000) / 100.0
            f["RH"], f["rh10"] = rh, rh - lag(rh, 10)
            if got[1037]:
                co2 = ffill(*zip(*got[1037]), g, 600_000)
                f["co2"], f["co210"], f["co2drop"] = co2, co2 - lag(co2, 10), roll(co2, 30, np.nanmax) - co2
        cm = self.cand_mask()
        for room, f in feats.items():
            c = cm[room]
            start = np.where(c & ~np.concatenate([[False], c[:-1]]), np.arange(len(c)), -1)
            start = np.maximum.accumulate(start)
            age = np.where(c, np.arange(len(c)) - start, np.nan)
            f["cand_age"] = np.minimum(age, 60.0)
            f["cand_drop"] = np.where(c & (start >= 1), feats[room]["T"][np.clip(start - 1, 0, None)] - feats[room]["T"], np.nan)
        ab = self.truth["absences"]
        home, away = self.spans_flag(ab["phone_home"]), self.spans_flag(ab["heatd"])
        for f in feats.values():
            f["home_age"], f["away_age"] = age_since(home, 600), age_since(away, 600)
        names = [n for s in cfg["feature_sets"].values() for n in s]
        nan = np.full(len(g), np.nan)
        X = {room: np.column_stack([f.get(n, nan) for n in names]) for room, f in feats.items()}
        return names, X

    def cand_mask(self):
        name = self.cfg["candidates"]
        if not name:
            return {r: np.zeros(len(self.grid), bool) for r in self.rooms}
        return self.spans_by_room(Episodes.from_csv(self.work / "runs" / f"{name}.csv", self.hi))

    def labels(self):
        cfg, t = self.cfg, self.truth
        g = self.grid
        excl = self.spans_by_room(Episodes.from_csv(self.work / "runs" / f"{cfg['exclude_episodes']}.csv", self.hi))
        y, w = {}, {}
        cand = self.cand_mask()
        absent = self.spans_flag(t["absences"]["negative"])
        for room in self.rooms:
            yr, wr = np.zeros(len(g)), np.full(len(g), cfg["unlabelled_weight"])
            wr[excl[room]] = 0.0
            wr[absent] = cfg["absence_weight"]
            for n in t["negatives"]:
                if n["room"] == room:
                    s = self.span_idx(n["from"], n["to"])
                    wr[s] = cfg["label_weight"]
            for p in t["positives"]:
                if p["room"] == room:
                    s = self.span_idx(p["from"], min(p["to"], p["from"] + cfg["pos_len_min"] * MIN))
                    yr[s] = 1.0
                    wr[s] = cfg["pos_weight"] / max(1, len(range(*s.indices(len(g)))))
            if cfg["candidates"]:
                wr[~cand[room]] = 0.0
            y[room], w[room] = yr, wr
        return y, w

    def local(self, day, hhmm):
        return int(datetime.fromisoformat(f"{day}T{hhmm}").replace(tzinfo=ZoneInfo(self.bench["timezone"])).timestamp() * 1000)

    def span_idx(self, a, b):
        return slice(max(0, (a - self.t0) // MIN), max(0, (b - self.t0) // MIN + 1))

    def spans_by_room(self, eps):
        out = {r: np.zeros(len(self.grid), bool) for r in self.rooms}
        for e in eps.rows:
            if e["room"] in out:
                out[e["room"]][self.span_idx(e["from"], eps.stop(e))] = True
        return out


def make_model(spec):
    if spec["kind"] == "lr":
        return make_pipeline(SimpleImputer(strategy="median", keep_empty_features=True), StandardScaler(), LogisticRegression(C=spec["C"], max_iter=300))
    return HistGradientBoostingClassifier(**{k: v for k, v in spec.items() if k != "kind"}, random_state=0)


class Detector:
    def __init__(self, cfg, feats):
        self.cfg, self.f = cfg, feats
        self.names, self.X = feats.build()
        self.y, self.w = feats.labels()
        self.tz = ZoneInfo(cfg["bench"]["timezone"])
        self.day = np.array([datetime.fromtimestamp(t / 1000, self.tz).strftime("%m-%d") for t in feats.grid])
        self.scorer = Scorer(cfg["bench"], feats.truth, feats.dump.valves(), feats.lo, feats.hi)
        self.hold = (feats.grid >= self.scorer.holdout_from)
        self.live = (feats.grid >= feats.lo)

    def cols(self, sets):
        wanted = [n for s in sets for n in self.cfg["feature_sets"][s]]
        return [self.names.index(n) for n in wanted]

    def stack(self, rooms, mask, cols):
        X = np.vstack([self.X[r][mask][:, cols] for r in rooms])
        y = np.concatenate([self.y[r][mask] for r in rooms])
        w = np.concatenate([self.w[r][mask] for r in rooms])
        return X, y, w

    def fit(self, spec, sets, mask, rooms=None):
        cols = self.cols(sets)
        X, y, w = self.stack(rooms or self.f.rooms, mask, cols)
        keep = w > 0
        m = make_model(spec)
        if spec["kind"] == "lr":
            m.fit(X[keep], y[keep], logisticregression__sample_weight=w[keep])
        else:
            m.fit(X[keep], y[keep], sample_weight=w[keep])
        return m, cols

    def scores(self, spec, sets, rooms=None):
        out = {r: np.full(len(self.f.grid), np.nan) for r in self.f.rooms}
        train = self.live & ~self.hold
        for day in sorted(set(self.day[train])):
            test = self.day == day
            m, cols = self.fit(spec, sets, train & ~test, rooms)
            for r in self.f.rooms:
                out[r][test] = m.predict_proba(self.X[r][test][:, cols])[:, 1]
        m, cols = self.fit(spec, sets, train, rooms)
        for r in self.f.rooms:
            out[r][self.hold] = m.predict_proba(self.X[r][self.hold][:, cols])[:, 1]
        return out

    def episodes(self, scores, ep, gate=None):
        rows = []
        g = self.f.grid
        gated = self.f.spans_flag(self.f.truth["absences"]["heatd"]) if gate else None
        cand = self.f.cand_mask() if self.cfg["candidates"] else None
        for room, s in scores.items():
            s = np.nan_to_num(s, nan=0.0)
            if cand is not None:
                s = s * cand[room]
            if ep["smooth"] > 1:
                s = roll(s, ep["smooth"], np.mean)
            open_, run, low, start, free = False, 0, 0, 0, 0
            for i in range(len(s)):
                if g[i] < self.f.lo:
                    continue
                if not open_:
                    run = run + 1 if s[i] >= ep["hi"] else 0
                    if run >= ep["sustain"] and i >= free and not (gated is not None and gated[i]):
                        open_, start, low = True, i, 0
                else:
                    low = low + 1 if s[i] < ep["lo"] else 0
                    held = i - start >= ep["hold"]
                    if (held and low >= ep["debounce"]) or i - start >= ep["max_len"]:
                        rows.append({"room": room, "from": int(g[start]), "to": int(g[i]), "source": "learned"})
                        open_, run, free = False, 0, i + ep["rearm"]
            if open_:
                rows.append({"room": room, "from": int(g[start]), "to": int(self.f.hi), "source": "learned"})
        return Episodes(rows, self.f.hi)

    def score(self, eps):
        return self.scorer.run(eps)


COLS = ("opens", "false_in_absence", "neg_hit", "neg_total", "pos_hit", "pos_total", "delay_median_min", "false_off_min", "false_valve_min", "pos_coverage")
HEAD = "| variant | " + " | ".join(("opens", "false in abs", "neg hit", "neg", "pos hit", "pos", "delay med", "false off min", "false valve min", "pos cov")) + " |\n|" + "---|" * 11


def line(name, res, split):
    s = res["splits"][split]
    return f"| {name} | " + " | ".join(f"{s[c]:.1f}" if isinstance(s[c], float) else str(s[c]) for c in COLS) + " |"


def morning(det, eps):
    t = det.f.cfg["bench"]["today"]
    t0, t1 = det.f.local(t["day"], t["from"]), det.f.local(t["day"], t["to"])
    return {r: [(datetime.fromtimestamp(e["from"] / 1000, det.tz).strftime("%H:%M"), round((eps.stop(e) - e["from"]) / MIN)) for e in eps.rows if e["room"] == r and e["from"] < t1 + 5 * MIN and eps.stop(e) > t0] for r in det.f.rooms}


def run_winlearn(path, over=None):
    cfg = merge(CONFIG, merge(json.loads(Path(path).read_text(encoding="utf-8")), over or {}))
    cfg["bench"] = merge(BENCH, json.loads(Path(cfg["bench"]).read_text(encoding="utf-8")))
    return cfg, Detector(cfg, Features(cfg))


def run_report(path):
    cfg, det = run_winlearn(path)
    ref = json.loads((det.f.work / "results.json").read_text())["results"]
    out = {"train": [HEAD], "holdout": [HEAD], "all": [HEAD]}
    day = ["", "## 11-29 morning (local, episodes per room: start, minutes)", ""]
    pos = ["", "## positives (all splits)", "", "| variant | room | source | hit | delay min |", "|---|---|---|---|---|"]
    for n in cfg["reference"]:
        for sp in out:
            out[sp].append(line(n, ref[n], sp))
        day.append(f"- {n}: {morning(det, Episodes.from_csv(det.f.work / 'runs' / f'{n}.csv', det.f.hi))}")
    for run in cfg["runs"]:
        c = merge(cfg, {k: v for k, v in run.items() if k in ("candidates", "pos_weight", "episode")})
        if "candidates" in run:
            c["candidates"] = run["candidates"]
        d = Detector(c, Features(c))
        spec = merge(c["models"][run["model"]], {"C": run["C"]} if "C" in run else {})
        eps = d.episodes(d.scores(spec, run["sets"]), c["episode"], run.get("gate", False))
        res = d.score(eps)
        for sp in out:
            out[sp].append(line(run["name"], res, sp))
        day.append(f"- {run['name']}: {morning(d, eps)}")
        pos += [f"| {run['name']} | {p['room']} | {p['source']} | {p['hit']} | {p['delay_min']} |" for p in res["splits"]["all"]["positives"]]
    lines = ["# Learned window detector", ""]
    for sp in ("train", "holdout", "all"):
        lines += [f"## {sp}" + (" (leave-one-day-out scores)" if sp == "train" else " (model fitted on train days only)" if sp == "holdout" else ""), ""] + out[sp] + [""]
    Path(cfg["work"], "learned.md").write_text("\n".join(lines + day + pos) + "\n", encoding="utf-8")


if __name__ == "__main__":
    run_report(sys.argv[1])
