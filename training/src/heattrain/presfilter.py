import bisect
import csv
import json
import math
from datetime import datetime, timedelta, timezone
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
    "temper_grid": [0.1, 0.25, 0.5, 1.0], "exit_grid": [1.0, 0.1, 0.01, 0.003, 0.001, 0.0003, 0.0001, 0.00001, 0.000001], "phone": {"eps_seen": 1e-3, "hold_min": 20.0, "damp_min": 60.0}, "sight_every": 15, "eval_every": 10, "night": [21, 9], "contact_edges": [0, 5, 10, 15, 20, 30, 45, 60, 80, 100, 130, 180, 300, 600], "contact_prior_min": 100.0, "contact_max_lr": 30.0,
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


def unknown_nights(dump, lo, hi, cfg):
    tz = ZoneInfo(cfg["timezone"])
    start, end = cfg["night"]
    slept = sorted(r["ts"] for r in dump.rows if r["bedtime"] is True)
    out = []
    day = datetime.fromtimestamp(lo * 60, timezone.utc).astimezone(tz).date() - timedelta(days=1)
    last = datetime.fromtimestamp(hi * 60, timezone.utc).astimezone(tz).date()
    while day <= last:
        a = int(datetime(day.year, day.month, day.day, start, tzinfo=tz).timestamp() * 1000)
        nxt = day + timedelta(days=1)
        b = int(datetime(nxt.year, nxt.month, nxt.day, end, tzinfo=tz).timestamp() * 1000)
        if not any(a <= t < b for t in slept):
            out.append((a, b))
        day += timedelta(days=1)
    return out


def labels(dump, lo, hi, cfg):
    lab = np.zeros(hi - lo, dtype=int)
    for a, b in unknown_nights(dump, lo, hi, cfg):
        lab[max(a // MIN - lo, 0):max(min(b // MIN - lo, hi - lo), 0)] = -1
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
        idx = idx[lab[idx + 1] >= 0]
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
        if s < 0:
            continue
        mod, weekend = clock.parts(lo + i)
        counts[int(weekend), mod // 60, s] += 1
    return (counts / counts.sum(2, keepdims=True)).tolist()


def fit_emissions(lab, lo, binned, cfg):
    out = {}
    for name, cs in CATS.items():
        c = np.full((len(cs), 3), cfg["emit_alpha"])
        for m, b in binned.items():
            if 0 <= m - lo < len(lab) and lab[m - lo] >= 0:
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
        if a >= 0 and s >= 0:
            c[max(int(np.searchsorted(edges, a, side="right")) - 1, 0), s] += 1
    home = c[:, 0] + c[:, 1]
    away = c[:, 2]
    lr = (away / away.sum()) / (home / home.sum())
    lr = np.clip(np.maximum.accumulate(lr), 1.0 / cfg["contact_max_lr"], cfg["contact_max_lr"])
    return {"edges": edges, "lr": lr.tolist(), "phone_minutes": int((age >= 0).sum())}


def fit_silence(lab, lo, rows, cfg):
    edges = cfg["silence_edges"]
    age = silence_ages(rows, lo, lo + len(lab))
    c = np.full((len(edges), 3), cfg["silence_alpha"])
    for a, s in zip(age, lab):
        if a >= 0 and s >= 0:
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


class PyFilter:
    def __init__(self, model, clock):
        self.m = model
        self.clock = clock
        self.bins, self.sight = {}, []
        self.phone_ever = False
        self.last_sight = self.last_recv = None
        self.ckpt = None
        self.cache = {}

    def watch(self, ts, recv, row):
        minute = ts // MIN
        self.last_recv = recv if self.last_recv is None else max(self.last_recv, recv)
        if self.ckpt is not None and minute <= self.ckpt[0]:
            return
        b = self.bins.setdefault(minute, {"away": False, "bt": set(), "motion": set(), "power": set()})
        b["away"] |= row["away"]
        b["bt"].add(row["bedtime"])
        b["motion"].add(row["motion"])
        b["power"].add(row["power"])

    def phone(self, ms):
        self.phone_ever = True
        self.last_sight = ms if self.last_sight is None else max(self.last_sight, ms)
        minute = ms // MIN
        if self.ckpt is None or minute > self.ckpt[0]:
            i = bisect.bisect_left(self.sight, minute)
            if i == len(self.sight) or self.sight[i] != minute:
                self.sight.insert(i, minute)

    def prior_at(self, minute):
        mod, weekend = self.clock.parts(minute)
        return np.array(self.m["prior"][int(weekend)][mod // 60])

    def matrix(self, minute):
        mod, weekend = self.clock.parts(minute)
        key = (mod, weekend, self.phone_ever)
        if key not in self.cache:
            self.cache[key] = transition_matrix(self.m, self.clock.feat(minute), self.phone_ever)
        return self.cache[key]

    def held(self, minute, hold):
        i = bisect.bisect_left(self.sight, minute)
        if i == len(self.sight):
            return False
        j = bisect.bisect_right(self.sight, minute)
        return j > 0 and self.sight[i] - self.sight[j - 1] <= hold

    def cap(self, alpha):
        a = alpha / alpha.sum()
        a[W] = min(a[W], self.m["phone"]["eps_seen"])
        return a / a.sum()

    def run(self, frm, alpha, to):
        hold = math.ceil(self.m["phone"]["hold_min"])
        binned = {k: cats(v) for k, v in self.bins.items()}
        sset = set(self.sight)
        for minute in range(frm + 1, to + 1):
            alpha = alpha @ self.matrix(minute)
            if minute in binned:
                alpha = alpha * emission(self.m, binned[minute])
            alpha = alpha / alpha.sum()
            if minute in sset or self.held(minute, hold):
                alpha = self.cap(alpha)
        return alpha

    def posterior(self, now_ms):
        m = self.m
        now = now_ms // MIN
        lo = now - int(m["lookback_h"] * 60)
        if self.ckpt is None:
            firsts = list(self.bins)[:1] + self.sight[:1]
            start = min(firsts) - 1 if firsts else lo
            self.ckpt = (start, self.prior_at(start))
        if lo > self.ckpt[0]:
            self.ckpt = (lo, self.run(self.ckpt[0], self.ckpt[1], lo))
            self.bins = {k: v for k, v in self.bins.items() if k > lo}
            i = bisect.bisect_right(self.sight, lo)
            self.sight = self.sight[i - 1:] if i else self.sight
        alpha = self.run(self.ckpt[0], self.ckpt[1], now)
        age = None if self.last_sight is None else max(now_ms - self.last_sight, 0) / MIN
        gap = None if self.last_recv is None else max(now_ms - self.last_recv, 0) / MIN
        if age is not None and age <= m["phone"]["hold_min"]:
            alpha = self.cap(alpha)
        if gap is not None:
            table = m["silence"]
            row = np.array(table["p"][max(int(np.searchsorted(table["edges"], gap, side="right")) - 1, 0)])
            if age is None:
                alpha = alpha * row
            else:
                excess = max(self.last_sight - self.last_recv, 0) / MIN
                weight = 1.0 / (1.0 + (excess / m["phone"]["damp_min"]) ** 2)
                c = m["contact"]
                lr = c["lr"][max(int(np.searchsorted(c["edges"], min(gap, age), side="right")) - 1, 0)]
                alpha = alpha * np.array([row[0], row[1], row[0] * lr ** weight])
        return alpha / alpha.sum()


def feed(dump, sight_every):
    events = [(r["t"], 0, r) for r in dump.rows]
    last = None
    for t in sorted(dump.phone):
        if last is None or t - last > MIN or (t // MIN) % sight_every == 0:
            events.append((t, 1, None))
        last = t
    events.sort(key=lambda e: (e[0], e[1]))
    return events


def hyper_eval(model, lab, lo, dump, clock, cfg):
    f = PyFilter(model, clock)
    events = feed(dump, cfg["sight_every"])
    ll, fa, miss, n, k = 0.0, 0, 0, 0, 0
    for minute in range(min(dump.phone) // MIN, lo + len(lab), cfg["eval_every"]):
        while k < len(events) and events[k][0] <= minute * MIN:
            t, kind, r = events[k]
            if kind == 0:
                f.watch(r["ts"], t, r)
            else:
                f.phone(t)
            k += 1
        s = lab[minute - lo]
        if s < 0:
            continue
        p = f.posterior(minute * MIN)
        ll += -math.log(max(p[s], 1e-9))
        away = p[W] * model["cost"]["miss_away"] > (1 - p[W]) * model["cost"]["false_away"]
        fa += int(away and s != W)
        miss += int((not away) and s == W)
        n += 1
    return ll / n, fa * cfg["eval_every"], miss * cfg["eval_every"]


def fit_hyper(model, lab, lo, dump, clock, cfg):
    best = None
    for t in cfg["temper_grid"]:
        for e in cfg["exit_grid"]:
            model["temper"], model["exit_logit"] = t, math.log(e)
            ll, fa, miss = hyper_eval(model, lab, lo, dump, clock, cfg)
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
    model["contact"] = fit_contact(lab, lo, dump, model["silence"], cfg)
    report["hyper"] = fit_hyper(model, lab, lo, dump, clock, cfg)
    report["minutes"] = {"home_awake": int((lab == A).sum()), "home_asleep": int((lab == Z).sum()), "away": int((lab == W).sum())}
    return model, report


EXPORT = {"since": "2026-10-28T00:00:00+00:00", "grace_min": 20.0, "min_gap_min": 25.0, "restart_marker": "commit"}


def lake_events(lake_dir):
    import pyarrow as pa
    import pyarrow.compute as pc
    import glob
    out = []
    for f in sorted(glob.glob(str(Path(lake_dir) / "raw" / "events" / "*.arrows"))):
        with open(f, "rb") as fh:
            t = pa.ipc.open_stream(fh).read_all()
        ts = pc.divide(t["ts"].cast(pa.int64()), 1000).to_pylist()
        kinds, details = t["kind"].to_pylist(), t["detail"].to_pylist()
        out += [(a, k, d) for a, k, d in zip(ts, kinds, details)]
    out.sort(key=lambda e: e[0])
    return out


def export_dump(lake_dir, labels_path, out_dir, cfg=EXPORT):
    since = int(datetime.fromisoformat(cfg["since"]).timestamp() * 1000)
    grace = int(cfg["grace_min"] * MIN)
    rows, away_ts, present, restarts, end = [], [], [], [], 0
    for ts, kind, detail in lake_events(lake_dir):
        d = json.loads(detail) if detail else {}
        if kind == "watch_state" and ts >= since:
            recv = int(d["received_ts"] // 1000) if d.get("received_ts") else ts
            bt = d.get("bedtime")
            rows.append(("W", recv, ts, int(bool(d.get("away"))), d.get("motion") or "", d.get("power") or "", "" if bt is None else int(bool(bt))))
            away_ts += [ts] if d.get("away") else []
            end = max(end, recv)
        elif kind == "phone_presence":
            present.append((ts, bool(d.get("present"))))
        elif kind == "startup" and cfg["restart_marker"] in (detail or "") and ts >= since:
            restarts.append(ts)
    spans, cur = [], None
    for ts, on in present:
        if on:
            cur = ts if cur is None else cur
        elif cur is not None:
            spans.append((cur, ts - grace))
            cur = None
    if cur is not None:
        spans.append((cur, end))
    for a, b in spans:
        rows += [("P", t, 0, 0, "", "", "") for t in range(a, b + 1, MIN)]
    rows += [("R", t, 0, 0, "", "", "") for t in restarts]
    rows.sort(key=lambda r: (r[1], "RWPT".index(r[0])))
    first_phone = spans[0][0]
    truth = [(a, b) for a, b in json.loads(Path(labels_path).read_text())["absences"]["away"] if a < first_phone - 3600000]
    for (a0, b0), (a1, b1) in zip(spans, spans[1:]):
        if a1 - b0 >= cfg["min_gap_min"] * MIN and any(b0 <= t <= a1 for t in away_ts):
            truth.append((b0, a1))
    out = Path(out_dir)
    out.mkdir(parents=True, exist_ok=True)
    with open(out / "rows.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["kind", "t", "ts", "away", "motion", "power", "bedtime"])
        w.writerows(rows)
    with open(out / "truth.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["start", "end"])
        w.writerows(sorted(truth))
    return {"rows": len(rows), "truth": len(truth), "first_phone": first_phone, "end": end}


def run_presfilter(dump_dir, out_path):
    model, report = fit(dump_dir)
    Path(out_path).write_text(json.dumps(model, indent=1))
    print(json.dumps(report))
