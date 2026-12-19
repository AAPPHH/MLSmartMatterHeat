import csv
import hashlib
import json
import sys
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo

import duckdb
import numpy as np
import torch
from torch import nn

from heattrain.winbench import CONFIG as BENCH, MIN, Scorer, Lake, Dump, merge, utc_ms

ROOMS = ["wohnzimmer", "schlafzimmer", "bad", "kueche"]
NODES = {5: "wohnzimmer", 6: "schlafzimmer", 7: "bad", 8: "kueche"}
FLUR_NEIGHBOURS = [0, 2, 3]
PAIRS = [(0, 2), (2, 3), (1, 0), (1, 2), (1, 3)]

FITKEYS = ["windows", "fit_windows", "fresh_min", "mask_pad_min", "folds", "steps", "lr", "hidden", "q_scale", "flur_range", "lam_q", "lam_f", "supply", "seed", "trim"]
REV = 2

PINN = {
    "windows": [5, 10, 20],
    "fit_windows": [10, 30],
    "fresh_min": 10,
    "mask_pad_min": 30,
    "folds": 4,
    "steps": 500,
    "lr": 0.02,
    "hidden": 24,
    "q_scale": 0.005,
    "flur_range": 3.0,
    "lam_q": 0.05,
    "lam_f": 0.02,
    "supply": 45.0,
    "seed": 1,
    "trim": 0.03,
    "alpha": 0.005,
    "confirm_min": 3,
    "close_min": 5,
    "off_ratio": 0.5,
    "hold_min": 10,
    "max_open_min": 90,
    "rearm_min": 5,
    "away": "heatd",
    "threads": 4,
    "variants": [
        {"name": "pinn_q", "flur": "none"},
        {"name": "pinn_fixedflur", "flur": "fixed"},
        {"name": "pinn_flur", "flur": "latent"},
    ],
    "veto": [],
}


def ffill(ms, vals, m0, n):
    arr = np.full(n, np.nan)
    arr[(ms // MIN + 1 - m0).clip(0, n - 1)] = vals
    seen = np.where(np.isnan(arr), -1, np.arange(n))
    last = np.maximum.accumulate(seen)
    out = np.where(last >= 0, arr[np.maximum(last, 0)], np.nan)
    return out, np.where(last >= 0, np.arange(n) - last, 10**6)


def unit(x):
    return np.where(x > 100, x / 100.0, x)


class Grid:
    def __init__(self, dump, tz, hi_ms):
        con = duckdb.connect()
        trv = con.sql(f"select ms, node, attribute, value from '{dump}/trv.csv' order by ms").fetchnumpy()
        wx = con.sql(f"select ms, temp_c, coalesce(radiation_wm2, 0) as rad from '{dump}/weather.csv' where kind='obs' order by ms").fetchnumpy()
        starts = [trv["ms"][(trv["node"] == n) & (trv["attribute"] == 0)].min() for n in NODES]
        self.m0 = int(max(starts) // MIN)
        self.n = int(hi_ms // MIN) - self.m0 + 1
        self.t = (self.m0 + np.arange(self.n)) * MIN
        T, V, S, age = [], [], [], []
        for node in NODES:
            for attr, store in ((0, T), (8, V), (18, S)):
                sel = (trv["node"] == node) & (trv["attribute"] == attr)
                v, a = ffill(trv["ms"][sel], unit(trv["value"][sel].astype(float)) if attr != 8 else np.minimum(trv["value"][sel].astype(float), 100.0), self.m0, self.n)
                store.append(v)
                if attr == 0:
                    age.append(a)
        self.T, self.V, self.S = np.stack(T, 1), np.stack(V, 1), np.stack(S, 1)
        self.age = np.stack(age, 1)
        self.To = ffill(wx["ms"], wx["temp_c"].astype(float), self.m0, self.n)[0]
        self.rad = ffill(wx["ms"], wx["rad"].astype(float), self.m0, self.n)[0]
        for a in (self.T, self.V, self.S):
            a[:] = np.where(np.isnan(a), np.nanmean(a), a)
        self.To = np.where(np.isnan(self.To), np.nanmean(self.To), self.To)
        self.rad = np.where(np.isnan(self.rad), 0.0, self.rad)
        zone = ZoneInfo(tz)
        local = [datetime.fromtimestamp(x / 1000, zone) for x in self.t]
        self.day = np.array([d.strftime("%Y-%m-%d") for d in local])
        self.tod = np.array([(d.hour * 60 + d.minute) / 1440.0 for d in local])

    def lag(self, a, k):
        out = np.empty_like(a)
        out[k:], out[:k] = a[:-k], a[:1]
        return out

    def roll_mean(self, a, k):
        c = np.cumsum(np.concatenate([np.zeros((1,) + a.shape[1:]), a]), 0)
        lo = np.maximum(np.arange(self.n) + 1 - k, 0)
        return (c[np.arange(self.n) + 1] - c[lo]) / (np.arange(self.n) + 1 - lo).reshape((-1,) + (1,) * (a.ndim - 1))

    def exog(self):
        ang = 2 * np.pi * self.tod
        cols = [np.sin(ang), np.cos(ang), np.sin(2 * ang), np.cos(2 * ang), self.To / 10.0, self.rad / 500.0]
        return np.column_stack(cols + [self.V / 100.0, self.roll_mean(self.V, 30) / 100.0])

    def flurfeat(self):
        ref = np.stack([self.T[:, [j for j in FLUR_NEIGHBOURS if j != i]].mean(1) for i in range(4)], 1)
        xf = np.zeros((self.n, 4, 10))
        for i in range(4):
            others = [j for j in range(4) if j != i]
            cols = [self.T[:, others] - ref[:, [i]], (self.T - self.lag(self.T, 10))[:, others], (self.T - self.lag(self.T, 30))[:, others], ((self.To - ref[:, i]) / 5.0)[:, None]]
            xf[:, i] = np.column_stack(cols)
        return ref, xf


def mlp(i, h, o):
    return nn.Sequential(nn.Linear(i, h), nn.Tanh(), nn.Linear(h, h), nn.Tanh(), nn.Linear(h, o))


def inv_softplus(x):
    return float(np.log(np.expm1(x)))


class Physics(nn.Module):
    def __init__(self, cfg, nq, nf, flur):
        super().__init__()
        self.cfg, self.flur = cfg, flur
        self.a = nn.Parameter(torch.full((4,), inv_softplus(0.002)))
        self.g = nn.Parameter(torch.full((4,), inv_softplus(0.002)))
        self.s = nn.Parameter(torch.full((4,), inv_softplus(1e-5)))
        self.u = nn.Parameter(torch.full((len(PAIRS),), inv_softplus(0.002)))
        self.f = nn.Parameter(torch.full((2,), inv_softplus(0.002)))
        self.q = mlp(nq, cfg["hidden"], 4)
        self.d = mlp(nf, cfg["hidden"], 1)
        for p in self.q[-1].parameters():
            nn.init.zeros_(p)
        for p in self.d[-1].parameters():
            nn.init.zeros_(p)
        self.mask = torch.zeros(4)
        self.mask[FLUR_NEIGHBOURS] = 1.0
        self.mask[1] = 1.0

    def flur_temp(self, ref, xf):
        if self.flur == "latent":
            return ref + self.cfg["flur_range"] * torch.tanh(self.d(xf)[..., 0])
        return ref

    def couple(self, T):
        out = torch.zeros_like(T)
        u = nn.functional.softplus(self.u)
        for k, (i, j) in enumerate(PAIRS):
            d = u[k] * (T[:, j] - T[:, i])
            out[:, i] = out[:, i] + d
            out[:, j] = out[:, j] - d
        return out

    def flux(self, d):
        T, V, To, rad, xq, ref, xf = d
        sp = nn.functional.softplus
        out = sp(self.a) * (To[:, None] - T) + sp(self.g) * V / 100.0 * (self.cfg["supply"] - T) + sp(self.s) * rad[:, None] + self.couple(T) + self.q(xq) * self.cfg["q_scale"]
        if self.flur != "none":
            tf = self.flur_temp(ref, xf)
            fv = sp(self.f)[[0, 1, 0, 0]]
            out = out + fv * self.mask * (tf - T)
        return out

    def residual(self, d, W):
        T = d[0]
        n = T.shape[0]
        c = torch.cat([torch.zeros(1, 4), torch.cumsum(self.flux(d), 0)])
        r = torch.full((n, 4), float("nan"))
        r[W:] = T[W:] - T[:-W] - (c[W:n] - c[: n - W])
        return r

    def delta_penalty(self, d, rows):
        if self.flur != "latent":
            return torch.zeros(())
        return ((self.flur_temp(d[5][rows], d[6][rows]) - d[5][rows]) ** 2).mean()


def positive_mask(grid, truth, pad):
    masked = np.zeros(grid.n, bool)
    for pos in truth["positives"]:
        a, b = (pos["from"] // MIN - grid.m0 - pad), (pos["to"] // MIN - grid.m0 + pad)
        masked[max(a, 0): max(b, 0)] = True
    return masked


class Pinn:
    def __init__(self, cfg, grid, truth, variant, scorer):
        self.cfg, self.grid, self.variant, self.scorer = cfg, grid, variant, scorer
        self.p = cfg["pinn"]
        ref, xf = grid.flurfeat()
        self.d = (torch.tensor(grid.T, dtype=torch.float32), torch.tensor(grid.V, dtype=torch.float32), torch.tensor(grid.To, dtype=torch.float32), torch.tensor(grid.rad, dtype=torch.float32), torch.tensor(grid.exog(), dtype=torch.float32), torch.tensor(ref, dtype=torch.float32), torch.tensor(xf, dtype=torch.float32))
        self.fresh = (grid.age <= self.p["fresh_min"]).all(1)
        self.masked = positive_mask(grid, truth, self.p["mask_pad_min"])

    def window_ok(self, W, masked=True):
        bad = ~self.fresh | (self.masked if masked else False)
        c = np.concatenate([[0], np.cumsum(bad)])
        ok = np.zeros(self.grid.n, bool)
        ok[W:] = (c[W + 1:] - c[: self.grid.n - W]) == 0
        return ok

    def fit(self, train):
        p = self.p
        torch.manual_seed(p["seed"])
        model = Physics(p, self.d[4].shape[1], self.d[6].shape[2], self.variant["flur"])
        opt = torch.optim.Adam(model.parameters(), lr=p["lr"])
        oks = {W: torch.tensor(self.window_ok(W) & train) for W in p["fit_windows"]}
        rows = torch.tensor(train)
        for step in range(p["steps"]):
            opt.zero_grad()
            loss = torch.zeros(())
            for W in p["fit_windows"]:
                r = model.residual(self.d, W)
                s = 0.05 * np.sqrt(W) + 0.05
                x = (r[oks[W]] / s)
                loss = loss + nn.functional.huber_loss(x, torch.zeros_like(x))
            q = model.q(self.d[4][rows])
            loss = loss + p["lam_q"] * ((q * p["q_scale"] / 0.003) ** 2).mean() + p["lam_f"] * model.delta_penalty(self.d, rows)
            loss.backward()
            opt.step()
        return model

    def trimmed(self, x):
        a = np.sort(np.abs(x))
        return float(np.sqrt(np.mean(a[: int(len(a) * (1 - self.p['trim']))] ** 2)))

    def zscore(self, model, train):
        with torch.no_grad():
            best = np.full((self.grid.n, 4), -np.inf)
            for W in self.p["windows"]:
                r = model.residual(self.d, W).numpy()
                ok = self.window_ok(W, False)
                sel = self.window_ok(W) & train
                sig = np.array([self.trimmed(r[sel, i]) for i in range(4)])
                best = np.maximum(best, np.where(ok[:, None], -r / sig, -np.inf))
        return np.where(np.isfinite(best), best, np.nan)

    def crossfit(self):
        g, p = self.grid, self.p
        hold = self.scorer.holdout_from
        lo = self.scorer.lo
        day_start = {d: i for i, d in reversed(list(enumerate(g.day)))}
        days = sorted(set(g.day))
        times = g.t
        train_days = [d for d in days if lo <= times[day_start[d]] + 12 * 3600 * 1000 < hold]
        blocks = [list(b) for b in np.array_split(train_days, p["folds"])]
        z = np.full((g.n, 4), np.nan)
        pre = times < hold
        for blk in blocks:
            inb = np.isin(g.day, blk)
            model = self.fit(pre & ~inb)
            zz = self.zscore(model, pre & ~inb)
            z[inb] = zz[inb]
        model = self.fit(pre)
        zz = self.zscore(model, pre)
        z[~pre] = zz[~pre]
        self.model = model
        self.params = {k: nn.functional.softplus(getattr(model, k)).detach().tolist() for k in ("a", "g", "s", "u", "f")}
        with torch.no_grad():
            off = (model.flur_temp(self.d[5], self.d[6]) - self.d[5]).numpy()
        self.params["flur_offset"] = {"train_std": off[pre].std(0).tolist(), "train_p01": np.quantile(off[pre], 0.01, axis=0).tolist(), "train_p99": np.quantile(off[pre], 0.99, axis=0).tolist(), "series": off[~pre].tolist()}
        return z


class Detector:
    def __init__(self, cfg, grid, away):
        self.cfg, self.p, self.grid, self.away = cfg, cfg["pinn"], grid, away

    def thresholds(self, z, sel, alpha):
        return np.array([np.nanquantile(z[sel & ~np.isnan(z[:, i]), i], 1 - alpha) for i in range(4)])

    def suppressed(self, t):
        return any(a <= t < b for a, b in self.away)

    def run(self, z, theta, lo, hi):
        p, g = self.p, self.grid
        rows = []
        for i, room in enumerate(ROOMS):
            on, cnt, quiet, start, rearm_until = False, 0, 0, 0, -1
            for k in range(g.n):
                t = int(g.t[k])
                if t < lo or t >= hi:
                    continue
                v = z[k, i]
                hot = (not np.isnan(v)) and v > theta[i]
                if not on:
                    cnt = cnt + 1 if hot else 0
                    if cnt >= p["confirm_min"] and k >= rearm_until and not self.suppressed(t):
                        on, start, quiet = True, t, 0
                        rows.append([room, t, None])
                else:
                    cool = np.isnan(v) or v < theta[i] * p["off_ratio"]
                    quiet = quiet + 1 if cool else 0
                    dur = (t - start) // MIN
                    if (quiet >= p["close_min"] and dur >= p["hold_min"]) or dur >= p["max_open_min"]:
                        rows[-1][2] = t
                        on, cnt, rearm_until = False, 0, k + p["rearm_min"]
        return rows


def write_episodes(rows, path, source):
    with open(path, "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["room", "from_ms", "to_ms", "source"])
        for room, a, b in sorted(rows, key=lambda r: r[1]):
            w.writerow([room, a, "" if b is None else b, source])


def read_spans(path):
    return [(int(r["from_ms"]), int(r["to_ms"])) for r in csv.DictReader(open(path))]


def read_episodes(path):
    return [[r["room"], int(r["from_ms"]), int(r["to_ms"]) if r["to_ms"] else None] for r in csv.DictReader(open(path))]


def veto(rows, z, grid, theta, pre_min, post_min):
    out = []
    for room, a, b in rows:
        i = ROOMS.index(room)
        k = int(a // MIN - grid.m0)
        win = z[max(k - pre_min, 0): k + post_min + 1, i]
        if np.nanmax(win, initial=-np.inf) > theta[i]:
            out.append([room, a, b])
    return out


def run_winpinn(path):
    raw = json.loads(Path(path).read_text(encoding="utf-8"))
    cfg = merge(merge(BENCH, {"pinn": PINN}), raw)
    p = cfg["pinn"]
    torch.set_num_threads(p["threads"])
    work = Path(cfg["work"])
    lake = Lake(cfg["lake"])
    lo = utc_ms(cfg["from"])
    hi = utc_ms(cfg["to"]) if cfg["to"] else Dump(cfg, lake).bounds() // MIN * MIN - MIN
    truth = json.loads((work / "labels.json").read_text())
    scorer = Scorer(cfg, truth, {}, lo, hi)
    grid = Grid(work / "dump", cfg["timezone"], hi)
    away = read_spans(work / "runs" / f"away_{p['away']}.csv") if p["away"] else []
    out = work / "pinn"
    out.mkdir(exist_ok=True)
    scored = (grid.t >= lo) & (grid.t < scorer.holdout_from)
    calib = scored & ~positive_mask(grid, truth, p["mask_pad_min"])
    absent = np.zeros(grid.n, bool)
    for a, b in truth["absences"]["negative"]:
        absent |= (grid.t >= a) & (grid.t < b)
    flurs = {v["name"]: v["flur"] for v in p["variants"] if "z" not in v}
    digest = lambda name: hashlib.sha1(json.dumps([REV, {k: p[k] for k in FITKEYS}, flurs[name], lo, int(scorer.holdout_from), int(hi)], sort_keys=True).encode()).hexdigest()[:10]
    zfile = lambda name: out / f"{name}.{digest(name)}.npy"
    for v in p["variants"]:
        zname = v.get("z", v["name"])
        key = zfile(zname)
        if key.exists():
            z = np.load(key)
        else:
            assert "z" not in v, f"z cache missing for {zname}"
            pinn = Pinn(cfg, grid, truth, v, scorer)
            z = pinn.crossfit()
            (out / f"{v['name']}.params.json").write_text(json.dumps(pinn.params))
            np.save(key, z)
        det = Detector(cfg, grid, away)
        theta = det.thresholds(z, calib, v.get("alpha", p["alpha"]))
        write_episodes(det.run(z, theta, lo, hi), work / "runs" / f"{v['name']}.csv", "pinn")
        write_episodes(Detector(cfg, grid, []).run(z, theta, lo, hi), work / "runs" / f"{v['name']}_nogate.csv", "pinn")
        print(v["name"], "theta", np.round(theta, 2).tolist(), "normal-minute exceed", [round(float(np.nanmean(z[scored & ~absent, i] > theta[i])), 4) for i in range(4)])
    for vt in p["veto"]:
        z = np.load(zfile(vt["z"]))
        base = read_episodes(work / "runs" / f"{vt['base']}.csv")
        theta = Detector(cfg, grid, []).thresholds(z, calib, vt["alpha"])
        write_episodes(veto(base, z, grid, theta, vt.get("pre_min", 10), vt.get("post_min", 0)), work / "runs" / f"{vt['name']}.csv", "pinn_veto")


if __name__ == "__main__":
    run_winpinn(sys.argv[1])
