import csv
import json
import math
from datetime import datetime, timezone
from pathlib import Path
from zoneinfo import ZoneInfo
import numpy as np
from scipy.optimize import minimize

MIN = 60_000
A, Z, W = 0, 1, 2
FEATURES = ["bias", "sin1", "cos1", "sin2", "cos2", "weekend"]
PRESFILTER = {
    "timezone": "Europe/Berlin", "fit_from": "2026-10-28T00:00:00+00:00", "fit_to": "2026-11-24T23:00:00+00:00",
    "sleep_hold_min": 120, "sleep_cap_min": 720, "lookback_h": 36.0, "emit_alpha": 0.5, "emit_floor": 0.02, "silence_alpha": 1.0, "silence_floor": 0.005,
    "silence_edges": [0, 10, 20, 30, 45, 60, 80, 100, 130, 180, 300, 600], "prior_alpha": 1.0, "pseudo_events": 1.0, "l2_grid": [10.0, 100.0, 1000.0, 10000.0], "cv_folds": 4,
    "temper_grid": [0.25, 0.5, 1.0], "exit_grid": [1.0, 0.1, 0.01, 0.003, 0.001, 0.0003, 0.0001], "phone": {"eps_seen": 1e-3, "stall_min": 60.0}, "contact_edges": [0, 5, 10, 15, 20, 30, 45, 60, 80, 100, 130, 180, 300, 600], "contact_prior_min": 100.0, "contact_max_lr": 30.0,
    "cost": {"false_away": 2.0, "miss_away": 1.0, "false_sleep": 3.0, "miss_sleep": 1.0, "sleep_margin": 0.5}, "log_every_min": 15,
}
CATS = {"away": ["0", "1"], "bedtime": ["0", "1", "n"], "motion": ["still", "moving", "mixed", "n"], "power": ["normal", "doze", "offbody", "n"]}


class Dump:
    def __init__(self, path):
        self.rows = []
        self.phone = []
        with open(Path(path) / "rows.csv", newline="") as f:
            for r in csv.DictReader(f):
                if r["kind"] == "W":
                    bt = r.get("bedtime", "")
                    self.rows.append({"t": int(r["t"]), "ts": int(r["ts"]), "away": r["away"] == "1", "motion": r["motion"] or None, "power": r["power"] or None, "bedtime": None if bt == "" else bt == "1"})
                elif r["kind"] == "P":
                    self.phone.append(int(r["t"]))
        with open(Path(path) / "truth.csv", newline="") as f:
            self.truth = [(int(r["start"]), int(r["end"])) for r in csv.DictReader(f)]


class Clock:
    def __init__(self, tz):
        self.tz = ZoneInfo(tz)
        self.cache = {}

    def parts(self, minute):
        h = minute // 60
        if h not in self.cache:
            t = datetime.fromtimestamp(h * 3600, timezone.utc).astimezone(self.tz)
            self.cache[h] = (t.hour, t.weekday() >= 5)
        hour, weekend = self.cache[h]
        return hour * 60 + minute % 60, weekend

    def feat(self, minute):
        mod, weekend = self.parts(minute)
        x = 2 * math.pi * mod / 1440.0
        return [1.0, math.sin(x), math.cos(x), math.sin(2 * x), math.cos(2 * x), float(weekend)]


def cats(b):
    bt = b["bt"] - {None}
    motion = b["motion"] - {None}
    power = b["power"] - {None}
    return {
        "away": "1" if b["away"] else "0",
        "bedtime": "n" if not bt else ("1" if True in bt else "0"),
        "motion": "n" if not motion else ("mixed" if len(motion) > 1 else next(iter(motion))),
        "power": next((p for p in ("offbody", "normal", "doze") if p in power), "n"),
    }


def bins(rows, lo, hi):
    out = {}
    for r in rows:
        m = r["ts"] // MIN
        if lo <= m < hi:
            b = out.setdefault(m, {"away": False, "bt": set(), "motion": set(), "power": set()})
            b["away"] |= r["away"]
            b["bt"].add(r["bedtime"])
            b["motion"].add(r["motion"])
            b["power"].add(r["power"])
    return {m: cats(b) for m, b in out.items()}


def sleep_episodes(rows, cfg):
    hold, cap = cfg["sleep_hold_min"] * MIN, cfg["sleep_cap_min"] * MIN
    out, start, last = [], None, None
    for r in sorted((r for r in rows if r["bedtime"] is not None), key=lambda r: r["ts"]):
        if start is not None and (not r["bedtime"] or r["ts"] - last > hold):
            out.append((start, min(min(r["ts"], last + hold), start + cap)))
            start = None
        if r["bedtime"]:
            start = r["ts"] if start is None else start
            last = r["ts"]
    if start is not None:
        out.append((start, min(last + hold, start + cap)))
    return out


def labels(dump, lo, hi, cfg):
    lab = np.zeros(hi - lo, dtype=int)
    for a, b in sleep_episodes(dump.rows, cfg):
        lab[max(a // MIN - lo, 0):max(min(b // MIN - lo, hi - lo), 0)] = Z
    for a, b in dump.truth:
        lab[max(a // MIN - lo, 0):max(min(b // MIN - lo + 1, hi - lo), 0)] = W
    return lab


def softmax_fit(x, y, lam, pseudo):
    n, f = x.shape
    classes = 2
    xm = x.mean(0)
    xa = np.vstack([x] + [xm[None]] * classes)
    ya = np.concatenate([y, [1, 2]])
    wa = np.concatenate([np.ones(n), [pseudo] * classes])
    pen = np.ones((classes, f))
    pen[:, 0] = 0.0

    def loss(theta):
        t = theta.reshape(classes, f)
        z = np.hstack([np.zeros((len(xa), 1)), xa @ t.T])
        z -= z.max(1, keepdims=True)
        lse = np.log(np.exp(z).sum(1))
        p = np.exp(z - lse[:, None])
        ll = (wa * (z[np.arange(len(ya)), ya] - lse)).sum()
        g = p.copy()
        g[np.arange(len(ya)), ya] -= 1.0
        grad = (wa[:, None] * g)[:, 1:].T @ xa
        return -ll + 0.5 * lam * (pen * t * t).sum(), (grad + lam * pen * t).ravel()

    init = np.zeros(classes * f)
    init[::f] = -8.0
    return minimize(loss, init, jac=True, method="L-BFGS-B").x.reshape(classes, f)


def logloss(theta, x, y):
    z = np.hstack([np.zeros((len(x), 1)), x @ theta.T])
    z -= z.max(1, keepdims=True)
    return float(-(z[np.arange(len(y)), y] - np.log(np.exp(z).sum(1))).mean())


def fit_transitions(lab, lo, clock, cfg):
    feats = np.array([clock.feat(lo + i) for i in range(len(lab))])
    out, report = {}, {}
    for s in (A, Z, W):
        others = [c for c in (A, Z, W) if c != s]
        idx = np.nonzero(lab[:-1] == s)[0]
        y = np.zeros(len(idx), dtype=int)
        for j, c in enumerate(others):
            y[lab[idx + 1] == c] = j + 1
        x = feats[idx + 1]
        day = (idx // 1440) % cfg["cv_folds"]
        best = None
        for lam in cfg["l2_grid"]:
            loss = 0.0
            for k in range(cfg["cv_folds"]):
                tr, te = day != k, day == k
                loss += logloss(softmax_fit(x[tr], y[tr], lam, cfg["pseudo_events"]), x[te], y[te]) * te.sum()
            loss /= len(y)
            best = (loss, lam) if best is None or loss < best[0] else best
        theta = softmax_fit(x, y, best[1], cfg["pseudo_events"])
        out[s] = {others[j]: theta[j].tolist() for j in range(2)}
        report[s] = {"lambda": best[1], "events": [int((y == j + 1).sum()) for j in range(2)], "cv_logloss": round(best[0], 6)}
    return out, report


def fit_prior(lab, lo, clock, cfg):
    counts = np.full((2, 24, 3), cfg["prior_alpha"])
    for i, s in enumerate(lab):
        mod, weekend = clock.parts(lo + i)
        counts[int(weekend), mod // 60, s] += 1
    return (counts / counts.sum(2, keepdims=True)).tolist()


def fit_emissions(lab, lo, binned, cfg):
    out = {}
    for name, cs in CATS.items():
        c = np.full((len(cs), 3), cfg["emit_alpha"])
        for m, b in binned.items():
            if 0 <= m - lo < len(lab):
                c[cs.index(b[name]), lab[m - lo]] += 1
        p = np.maximum(c / c.sum(0, keepdims=True), cfg["emit_floor"])
        out[name] = {k: p[i].tolist() for i, k in enumerate(cs)}
    return out


def silence_ages(rows, lo, hi):
    recv = np.full(hi - lo, -1, dtype=np.int64)
    for r in rows:
        m = r["t"] // MIN
        if lo <= m < hi:
            recv[m - lo] = m
    age = np.full(hi - lo, -1.0)
    last = None
    for i in range(hi - lo):
        if recv[i] >= 0:
            last = recv[i]
        if last is not None:
            age[i] = lo + i - last
    return age


def contact_ages(rows, phone, lo, hi):
    watch = silence_ages(rows, lo, hi)
    seen = np.zeros(hi - lo, dtype=bool)
    for t in phone:
        if lo <= t // MIN < hi:
            seen[t // MIN - lo] = True
    out, last = np.full(hi - lo, -1.0), None
    for i in range(hi - lo):
        last = lo + i if seen[i] else last
        if last is not None and watch[i] >= 0:
            out[i] = min(watch[i], lo + i - last)
    return out, watch


def fit_contact(lab, lo, dump, base, cfg):
    edges = cfg["contact_edges"]
    age, _ = contact_ages(dump.rows, dump.phone, lo, lo + len(lab))
    prior = np.array([base["p"][max(int(np.searchsorted(base["edges"], e, side="right")) - 1, 0)] for e in edges]) * cfg["contact_prior_min"]
    c = prior.copy()
    for a, s in zip(age, lab):
        if a >= 0:
            c[max(int(np.searchsorted(edges, a, side="right")) - 1, 0), s] += 1
    p = c / c.sum(0, keepdims=True)
    lr = np.minimum(np.maximum.accumulate(p[:, 2] / p[:, :2].max(1)), cfg["contact_max_lr"])
    home = np.minimum(np.maximum(p[:, :2], (p[:, 2] / cfg["contact_max_lr"])[:, None]), (p[:, 2] / lr)[:, None])
    return {"edges": edges, "p": np.hstack([home, p[:, 2:]]).tolist(), "phone_minutes": int((age >= 0).sum())}


def fit_silence(lab, lo, rows, cfg):
    edges = cfg["silence_edges"]
    age = silence_ages(rows, lo, lo + len(lab))
    c = np.full((len(edges), 3), cfg["silence_alpha"])
    for a, s in zip(age, lab):
        if a >= 0:
            c[max(int(np.searchsorted(edges, a, side="right")) - 1, 0), s] += 1
    return {"edges": edges, "p": np.maximum(c / c.sum(0, keepdims=True), cfg["silence_floor"]).tolist()}


def transition_matrix(model, feat, phone_active):
    p = np.zeros((3, 3))
    f = np.array(feat)
    for s in range(3):
        z = {s: 0.0}
        z.update({int(d): float(np.dot(v, f)) + (model["exit_logit"] if s == W and phone_active else 0.0) for d, v in model["trans"][str(s)].items()})
        top = max(z.values())
        e = {k: math.exp(v - top) for k, v in z.items()}
        tot = sum(e.values())
        for k, v in e.items():
            p[s, k] = v / tot
    return p


def emission(model, b):
    out = np.ones(3)
    for name in CATS:
        out *= np.array(model["emit"][name][b[name]])
    return out ** model["temper"]


def stalled(model, last_recv, last_sight):
    return last_recv is not None and last_sight is not None and last_sight - last_recv > model["phone"]["stall_min"]


def stream(model, lab, lo, dump, clock):
    mod, weekend = clock.parts(lo)
    alpha = np.array(model["prior"][int(weekend)][mod // 60])
    sight = {t // MIN for t in dump.phone}
    by_recv = bins([dict(r, ts=r["t"]) for r in dump.rows], lo, lo + len(lab))
    recv = {r["t"] // MIN for r in dump.rows}
    out = np.zeros((len(lab), 3))
    out[0] = alpha
    last_recv, last_sight = None, None
    cache = {}
    for i in range(1, len(lab)):
        m = lo + i
        active = last_sight is not None and m - last_sight <= model["lookback_h"] * 60 and not stalled(model, last_recv, last_sight)
        key = (clock.parts(m)[0], clock.parts(m)[1], active)
        if key not in cache:
            cache[key] = transition_matrix(model, clock.feat(m), active)
        alpha = alpha @ cache[key]
        if m in by_recv:
            alpha = alpha * emission(model, by_recv[m])
        if m in sight:
            alpha = alpha * np.array([1.0, 1.0, model["phone"]["eps_seen"]])
        alpha = alpha / alpha.sum()
        last_recv = m if m in recv else last_recv
        last_sight = m if m in sight else last_sight
        post = alpha
        if last_recv is not None:
            gap, table = m - last_recv, model["silence"]
            if last_sight is not None and m - last_sight <= model["lookback_h"] * 60:
                gap, table = min(gap, m - last_sight), model["silence_phone"]
            if not stalled(model, last_recv, last_sight):
                post = alpha * np.array(table["p"][max(int(np.searchsorted(table["edges"], gap, side="right")) - 1, 0)])
        out[i] = post / post.sum()
    return out


def stream_cost(post, lab, cost, first=0):
    post, lab = post[first:], lab[first:]
    away = post[:, W] * cost["miss_away"] > (1 - post[:, W]) * cost["false_away"]
    wrong = away != (lab == W)
    ll = -np.log(np.maximum(post[np.arange(len(lab)), lab], 1e-9)).mean()
    return float(ll), int((away & (lab != W)).sum()), int((~away & (lab == W)).sum())


def fit_hyper(model, lab, lo, dump, clock, cfg):
    best = None
    first = min(dump.phone) // MIN - lo
    for t in cfg["temper_grid"]:
        for e in cfg["exit_grid"]:
            model["temper"], model["exit_logit"] = t, math.log(e)
            ll, fa, miss = stream_cost(stream(model, lab, lo, dump, clock), lab, model["cost"], first)
            best = (ll, t, e, fa, miss) if best is None or ll < best[0] else best
    model["temper"], model["exit_logit"] = best[1], math.log(best[2])
    return {"temper": best[1], "exit_scale": best[2], "fit_logloss": round(best[0], 5), "fit_false_away_min": best[3], "fit_missed_away_min": best[4]}


def fit(dump_dir, cfg=PRESFILTER):
    dump = Dump(dump_dir)
    clock = Clock(cfg["timezone"])
    lo = int(datetime.fromisoformat(cfg["fit_from"]).timestamp() * 1000) // MIN
    hi = int(datetime.fromisoformat(cfg["fit_to"]).timestamp() * 1000) // MIN
    lab = labels(dump, lo, hi, cfg)
    trans, report = fit_transitions(lab, lo, clock, cfg)
    model = {
        "version": 1, "features": FEATURES, "lookback_h": cfg["lookback_h"], "temper": 1.0, "exit_logit": 0.0,
        "trans": {str(s): {str(d): v for d, v in t.items()} for s, t in trans.items()},
        "prior": fit_prior(lab, lo, clock, cfg), "emit": fit_emissions(lab, lo, bins(dump.rows, lo, hi), cfg), "silence": fit_silence(lab, lo, dump.rows, cfg),
        "phone": cfg["phone"], "cost": cfg["cost"], "log_every_min": cfg["log_every_min"],
    }
    model["silence_phone"] = fit_contact(lab, lo, dump, model["silence"], cfg)
    report["hyper"] = fit_hyper(model, lab, lo, dump, clock, cfg)
    report["minutes"] = {"home_awake": int((lab == A).sum()), "home_asleep": int((lab == Z).sum()), "away": int((lab == W).sum())}
    return model, report


class Reference:
    def __init__(self, model, clock):
        self.m = model
        self.clock = clock

    def posterior(self, rows, phone, now_ms):
        m = self.m
        now = now_ms // MIN
        lo = now - int(m["lookback_h"] * 60)
        recs = [r for r in rows if r["t"] <= now_ms]
        binned = bins(recs, lo, now + 1)
        sightings = [t for t in phone if t <= now_ms]
        seen = {t // MIN for t in sightings}
        mod, weekend = self.clock.parts(lo)
        alpha = np.array(m["prior"][int(weekend)][mod // 60])
        last_recv = max((r["t"] for r in recs), default=None)
        last_sight = max(sightings, default=None)
        stall = stalled(m, None if last_recv is None else last_recv / MIN, None if last_sight is None else last_sight / MIN)
        active = bool(sightings) and (now_ms - max(sightings)) / MIN <= m["lookback_h"] * 60 and not stall
        for i in range(lo + 1, now + 1):
            alpha = alpha @ transition_matrix(m, self.clock.feat(i), active)
            if i in binned:
                alpha = alpha * emission(m, binned[i])
            if i in seen:
                alpha = alpha * np.array([1.0, 1.0, m["phone"]["eps_seen"]])
            alpha = alpha / alpha.sum()
        if recs and not stall:
            gap = (now_ms - max(r["t"] for r in recs)) / MIN
            table = m["silence"]
            if sightings and (now_ms - max(sightings)) / MIN <= m["lookback_h"] * 60:
                gap = min(gap, (now_ms - max(sightings)) / MIN)
                table = m["silence_phone"]
            k = max(int(np.searchsorted(table["edges"], gap, side="right")) - 1, 0)
            alpha = alpha * np.array(table["p"][k])
        return alpha / alpha.sum()


def run_presfilter(dump_dir, out_path):
    model, report = fit(dump_dir)
    Path(out_path).write_text(json.dumps(model, indent=1))
    print(json.dumps(report))
