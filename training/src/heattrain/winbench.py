import bisect
import csv
import hashlib
import json
import os
import subprocess
import sys
import tomllib
from datetime import datetime, timedelta, timezone
from pathlib import Path
from statistics import median
from zoneinfo import ZoneInfo

import duckdb
import numpy as np
import pyarrow as pa
import pyarrow.ipc as ipc
from heattrain.thermal import RoomMap, load_meta

MIN = 60_000
DAY = 24 * 60 * MIN
STEP = 20_000
REPO = Path(__file__).resolve().parents[3]

CONFIG = {
    "lake": None,
    "work": None,
    "heatd_toml": None,
    "bundle": None,
    "timezone": "Europe/Berlin",
    "from": None,
    "to": None,
    "holdout_days": 5,
    "rooms": ["wohnzimmer", "schlafzimmer", "bad", "kueche"],
    "air_nodes": [11, 12],
    "air_clusters": [1026, 1029, 1037],
    "trv_attributes": [0, 8, 18],
    "still_contact_timeout_min": 180,
    "absence": {"min_min": 30, "pad_min": 10, "guard_min": 20, "leave_kinds": ["presence_leave"], "arrive_kinds": ["presence_arrive"]},
    "today": {},
    "confirmed": [],
    "hit": {"before_min": 2, "after_min": 15, "soft_after_min": 20},
    "match_min": 5,
    "answer_pad_min": 10,
    "parallel": 2,
    "rebuild": False,
    "shadow_since": None,
    "bundles_dir": None,
    "bundle_edge_utc": "04:00",
    "production_baseline": "heatd",
    "gates": {},
    "variants": [
        {"name": "v3_logged", "kind": "live"},
        {"name": "fusion_logged_shadow", "kind": "live_shadow"},
    ]
    + [
        {"name": f"{m}_{g or 'nogate'}", "kind": "replay", "mode": mode, "engine": eng, "away": g, "fidelity": ref}
        for m, mode, eng, ref in (("v3_replay", "v3", None, "v3_logged"), ("fusion_learned_replay", "fusion", "learned", "fusion_logged_shadow"), ("fusion_physics_replay", "fusion", "physics", "fusion_logged_shadow"))
        for g in ("signal_gate", "heatd", "oracle", None)
    ],
}


def merge(base, over):
    out = dict(base)
    for k, v in over.items():
        out[k] = merge(base[k], v) if isinstance(v, dict) and isinstance(base.get(k), dict) else v
    return out


def utc_ms(text):
    return int(datetime.strptime(text, "%Y-%m-%dT%H:%M").replace(tzinfo=timezone.utc).timestamp() * 1000)


def stamp(ms):
    return datetime.fromtimestamp(ms / 1000, timezone.utc).strftime("%Y-%m-%dT%H:%M")


def overlap(a0, a1, b0, b1):
    return a0 < b1 and b0 < a1


def clip(spans, lo, hi):
    return [(max(a, lo), min(b, hi)) for a, b in spans if overlap(a, b, lo, hi)]


def subtract(spans, cuts):
    out = []
    for a, b in spans:
        parts = [(a, b)]
        for c0, c1 in cuts:
            nxt = []
            for p0, p1 in parts:
                if not overlap(p0, p1, c0, c1):
                    nxt.append((p0, p1))
                    continue
                if p0 < c0:
                    nxt.append((p0, c0))
                if c1 < p1:
                    nxt.append((c1, p1))
            parts = nxt
        out += parts
    return out


class Lake:
    def __init__(self, root):
        self.root = Path(root)
        self.con = duckdb.connect()
        self.con.sql("set TimeZone='UTC'")
        self.ready = set()

    def raw_tables(self, table, skip):
        files = sorted(p for p in (self.root / "raw" / table).glob("*.arrows") if p.name.split(".")[0] not in skip)
        return [ipc.open_stream(p).read_all() for p in files]

    def view(self, table):
        if table in self.ready:
            return table
        base = self.root / "parquet" / table
        days = {p.name[5:] for p in base.glob("date=*")} if base.exists() else set()
        parts = []
        if days:
            parts.append(f"select * exclude (date) from read_parquet('{(base / '**' / 'part.parquet').as_posix()}', hive_partitioning=true, union_by_name=true)")
        raw = [t for t in self.raw_tables(table, days) if t.num_rows]
        if raw:
            self.con.register(f"{table}_raw", pa.concat_tables(raw, promote_options="permissive"))
            parts.append(f"select * from {table}_raw")
        self.con.sql(f"create view {table} as " + " union all by name ".join(parts))
        self.ready.add(table)
        return table

    def rows(self, sql):
        return self.con.sql(sql).fetchall()


MS = "round(epoch(ts)*1000)::bigint"


class Dump:
    def __init__(self, cfg, lake):
        self.cfg = cfg
        self.lake = lake
        self.dir = Path(cfg["work"]) / "dump"
        self.toml = tomllib.loads(Path(cfg["heatd_toml"]).read_text(encoding="utf-8"))
        self.meta = load_meta(lake.root)
        self.rm = RoomMap.from_conf(self.toml, self.meta)

    def write(self, name, header, rows):
        with open(self.dir / name, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(header)
            w.writerows(rows)

    def build(self):
        self.dir.mkdir(parents=True, exist_ok=True)
        ids = ",".join(map(str, sorted({n for m in self.rm.maps for ns in m.values() for n in ns})))
        attrs = ",".join(map(str, self.cfg["trv_attributes"]))
        v = self.lake.view("attribute_reports")
        self.write("trv.csv", ["ms", "node", "attribute", "value"], self.lake.rows(f"select {MS}, try_cast(node as bigint), attribute, coalesce(v_i64::double, v_f64) from {v} where cluster=513 and attribute in ({attrs}) and try_cast(node as bigint) in ({ids}) order by ts"))
        v = self.lake.view("device_readings")
        nodes, clusters = ",".join(map(str, self.cfg["air_nodes"])), ",".join(map(str, self.cfg["air_clusters"]))
        self.write("air.csv", ["ms", "node", "cluster", "value"], self.lake.rows(f"select {MS}, try_cast(node as bigint), cluster, value from {v} where try_cast(node as bigint) in ({nodes}) and cluster in ({clusters}) and value is not null order by ts"))
        v = self.lake.view("weather")
        self.write("weather.csv", ["ms", "kind", "issued_ms", "temp_c", "wind_ms", "radiation_wm2"], self.lake.rows(f"select {MS}, kind, null, temp_c, wind_ms, radiation_wm2 from {v} where kind='obs' order by ts"))
        v = self.lake.view("labels")
        self.write("labels.csv", ["ms", "room", "source", "device", "window_open", "answer"], self.lake.rows(f"select {MS}, room, source, device, window_open, answer from {v} where source='window' order by ts"))
        v = self.lake.view("events")
        self.write("events.csv", ["ms", "kind", "source", "detail"], self.lake.rows(f"select {MS}, kind, source, detail from {v} where kind='window_episode' order by ts"))
        (self.dir / "meta.json").write_text(json.dumps(self.meta))
        (self.dir / "config.toml").write_text(Path(self.cfg["heatd_toml"]).read_text(encoding="utf-8"), encoding="utf-8")
        (self.dir / "bundle.json").write_bytes(Path(self.cfg["bundle"]).read_bytes())

    def bounds(self):
        last = lambda name: max(int(r["ms"]) for r in csv.DictReader(open(self.dir / name)))
        return min(last("trv.csv"), last("air.csv"))

    def valves(self):
        series = {}
        for r in csv.DictReader(open(self.dir / "trv.csv")):
            if r["attribute"] == "8" and r["value"]:
                series.setdefault((int(r["node"]), 8), []).append((int(r["ms"]) / 1000.0, float(r["value"])))
        series = {k: tuple(np.array(x) for x in zip(*v)) for k, v in series.items()}
        out = {}
        for room in self.rm.rooms:
            s = self.rm.stitch(series, 8, self.rm.pieces(room))
            if s is not None and len(s[0]):
                out[room] = [(int(round(t * 1000)), float(v)) for t, v in zip(*s)]
        return out


class Truth:
    def __init__(self, cfg, lake, lo, hi):
        self.cfg, self.lake, self.lo, self.hi = cfg, lake, lo, hi
        self.tz = ZoneInfo(cfg["timezone"])

    def local_ms(self, day, hhmm):
        d = datetime.fromisoformat(f"{day}T{hhmm}").replace(tzinfo=self.tz)
        return int(d.timestamp() * 1000)

    def events(self, kinds):
        v = self.lake.view("events")
        names = ",".join(f"'{k}'" for k in kinds)
        return [(ms, kind, json.loads(d) if d else {}) for ms, kind, d in self.lake.rows(f"select {MS}, kind, detail from {v} where kind in ({names}) order by ts")]

    def state_runs(self, states, end):
        out, start = [], None
        for ms, flag in states:
            if flag and start is None:
                start = ms
            if not flag and start is not None:
                out.append((start, ms))
                start = None
        if start is not None:
            out.append((start, end))
        return out

    def heatd_gate(self, end):
        rows = self.lake.rows(f"select {MS}, inputs.occupancy, inputs.contact_age_min from {self.lake.view('decisions')} where inputs.occupancy is not null and ts <= to_timestamp({end} / 1000.0) order by ts")
        limit = self.cfg["still_contact_timeout_min"] * MIN
        away, fresh = [], []
        for i, (ms, occ, age) in enumerate(rows):
            nxt = rows[i + 1][0] if i + 1 < len(rows) else end
            if occ != "away":
                continue
            away.append((ms, nxt))
            if age is not None and age * MIN <= limit:
                fresh.append((ms, min(nxt, ms + int(limit - age * MIN))))
        return self.join(away), self.join(fresh)

    def join(self, spans):
        merged = []
        for x in sorted(spans):
            if x[1] <= x[0]:
                continue
            if merged and x[0] <= merged[-1][1]:
                merged[-1] = (merged[-1][0], max(merged[-1][1], x[1]))
            else:
                merged.append(x)
        return merged

    def signal_gate(self, ev, legs, phone_home, end):
        a = self.cfg["absence"]
        watch = sorted((max(ms, d["received_ts"] // 1000) if d.get("received_ts") else ms, ms, d) for ms, k, d in ev if k == "watch_state" and d.get("device"))
        away = self.state_runs([(know, bool(d["away"])) for know, _, d in watch if d.get("away") is not None], end)
        base = away + [(s + a["guard_min"] * MIN, e) for s, e in legs]
        return subtract(self.join(base), phone_home)

    def causal_gate(self, g, ev, lo, end):
        legs = sorted((ms, k in self.cfg["absence"]["leave_kinds"]) for ms, k, _ in ev if k in self.cfg["absence"]["leave_kinds"] + self.cfg["absence"]["arrive_kinds"])
        phone = sorted((ms, bool(d.get("present"))) for ms, k, d in ev if k == "phone_presence")
        live = sorted((d.get("received_ts") // 1000 if d.get("received_ts") else ms) for ms, k, d in ev if k == "watch_state" and d.get("device") and not d.get("queued"))
        last = lambda seq, key, t: seq[i - 1] if (i := bisect.bisect_right(seq, t, key=key)) else None
        spans, start = [], None
        for t in range(lo // MIN * MIN, end, MIN):
            leg, ph, lv = last(legs, lambda x: x[0], t), last(phone, lambda x: x[0], t), last(live, lambda x: x, t)
            home = ph is not None and ph[1]
            ev_leave = g.get("guard_min") is not None and leg is not None and leg[1] and g["guard_min"] * MIN <= t - leg[0] <= g.get("hold_max_min", 1e9) * MIN
            silent = lv is None or t - lv >= g.get("silent_min", 0) * MIN
            ev_phone = g.get("phone_min") is not None and ph is not None and not ph[1] and t - ph[0] >= g["phone_min"] * MIN and silent and t - ph[0] <= g.get("hold_max_min", 1e9) * MIN
            ev_watch = g.get("watch_min") is not None and lv is not None and t - lv >= g["watch_min"] * MIN
            on = (ev_leave or ev_phone or ev_watch) and not home
            if on and start is None:
                start = t
            if not on and start is not None:
                spans.append((start, t))
                start = None
        if start is not None:
            spans.append((start, end))
        return spans

    def absences(self):
        a = self.cfg["absence"]
        ev = self.events(["watch_state", "presence_leave", "presence_arrive", "phone_presence"])
        watch = [(ms, bool(d.get("away"))) for ms, k, d in ev if k == "watch_state" and d.get("device") and d.get("away") is not None]
        watch_runs = self.state_runs(watch, self.hi)
        legs = [(ms, k in a["leave_kinds"]) for ms, k, _ in ev if k in a["leave_kinds"] + a["arrive_kinds"]]
        leave_runs = self.state_runs(legs, self.hi)
        phone = [(ms, bool(d.get("present"))) for ms, k, d in ev if k == "phone_presence"]
        phone_home = self.state_runs(phone, self.hi)
        phone_gone = self.state_runs([(ms, not p) for ms, p in phone], self.hi)
        merged = []
        for s in sorted(watch_runs + leave_runs):
            if merged and s[0] <= merged[-1][1]:
                merged[-1] = (merged[-1][0], max(merged[-1][1], s[1]))
            else:
                merged.append(s)
        runs = [r for r in subtract(merged, phone_home) if r[1] - r[0] >= a["min_min"] * MIN]
        padded = [(s + a["pad_min"] * MIN, e) for s, e in runs if e - s - a["pad_min"] * MIN > 0]
        heatd, heatd_fresh = self.heatd_gate(self.hi)
        gates = {n: self.causal_gate(g, ev, self.lo, self.hi) for n, g in self.cfg["gates"].items()}
        return {**gates, "signal_gate": self.signal_gate(ev, leave_runs, phone_home, self.hi), "heatd": heatd, "heatd_fresh": heatd_fresh, "watch_runs": watch_runs, "leave_runs": leave_runs, "phone_home": phone_home, "phone_gone": phone_gone, "away": runs, "negative": padded}

    def answers(self):
        v = self.lake.view("labels")
        rows = self.lake.rows(f"select {MS}, room, answer, window_open, label_id, voided_label_id from {v} where source in ('window','void') order by ts")
        dead = {r[4] for r in rows if r[2] == "voided"} | {r[5] for r in rows if r[5]}
        eps = [d for _, k, d in self.events(["window_episode"]) if k == "window_episode"]
        pad = self.cfg["answer_pad_min"] * MIN
        out = []
        for ms, room, answer, open_, label_id, _ in rows:
            if answer not in ("yes", "no") or label_id in dead or ms < 10**12:
                continue
            ep = [e for e in eps if e["room"] == room and e["start_ms"] - 30 * MIN <= ms <= e["end_ms"] + 30 * MIN]
            span = (min(e["start_ms"] for e in ep), max(e["end_ms"] for e in ep)) if ep else (ms - pad, ms)
            out.append({"room": room, "answer": answer, "ts": ms, "from": span[0], "to": span[1], "episode": bool(ep)})
        return out

    def build(self):
        ab = self.absences()
        ans = self.answers()
        t = {"open": [], "closed": [], "unscored_open": [], **self.cfg["today"]}
        t0, t1 = (self.local_ms(t["day"], t["from"]), self.local_ms(t["day"], t["to"])) if self.cfg["today"] else (0, 0)
        neg, pos = [], []
        stated = set(t["open"]) | set(t["closed"])
        for a in ans:
            if a["room"] in stated and t0 <= a["ts"] <= t1 + 15 * MIN:
                continue
            (neg if a["answer"] == "no" else pos).append({"room": a["room"], "from": a["from"], "to": a["to"], "source": "answer", "soft": False, "ts": a["ts"], "episode": a["episode"]})
        for room, s, e in self.cfg["confirmed"]:
            pos.append({"room": room, "from": utc_ms(s), "to": utc_ms(e), "source": "confirmed", "soft": False})
        for room in t["open"]:
            pos.append({"room": room, "from": t0, "to": t1, "source": "today", "soft": True})
        for room in t["closed"]:
            neg.append({"room": room, "from": t0, "to": t1, "source": "today", "soft": False})
        sup = [ms for ms, k, d in self.events(["window_suppressed"]) if d.get("reason") == "away" and self.lo <= ms <= self.hi]
        inside = lambda spans: sum(any(a <= ms < b for a, b in spans) for ms in sup)
        keep = lambda x: x["to"] > self.lo and x["from"] < self.hi
        return {
            "range": [self.lo, self.hi],
            "rules": {
                "absence": "union of watch_state away runs and presence_leave to presence_arrive spans, minus phone_presence present intervals, runs of at least min_min minutes, negative window starts pad_min after leaving; every new open alarm starting inside is false",
                "answers": "labels source window answer yes/no, voided answers dropped, interval = overlapping window_episode else answer time minus pad",
                "confirmed": "user confirmed episodes from docs/heatd.md, UTC",
                "today": "user statement: listed rooms open or closed in the given local time span, flur has no thermostat and is not scored",
            },
            "gate_check": {"logged_away_suppressions": len(sup), "inside_signal_gate": inside(ab["signal_gate"]), "inside_heatd": inside(ab["heatd"]), "inside_heatd_fresh": inside(ab["heatd_fresh"]), "inside_oracle": inside(ab["away"])},
            "absences": {k: [list(x) for x in v] for k, v in ab.items()},
            "negatives": [x for x in neg if keep(x)],
            "positives": [x for x in pos if keep(x)],
            "dropped": {"negatives": [x for x in neg if not keep(x)], "positives": [x for x in pos if not keep(x)]},
            "unscored": {"room": t["unscored_open"], "from": t0, "to": t1},
        }


class Episodes:
    def __init__(self, rows, end):
        self.rows = sorted(rows, key=lambda r: r["from"])
        self.end = end

    @classmethod
    def from_csv(cls, path, end):
        rows = [{"room": r["room"], "from": int(r["from_ms"]), "to": int(r["to_ms"]) if r["to_ms"] else None, "source": r["source"]} for r in csv.DictReader(open(path))]
        return cls(rows, end)

    def stop(self, e):
        return e["to"] if e["to"] is not None else self.end

    def open_at(self, room, t):
        return any(e["room"] == room and e["from"] <= t < self.stop(e) for e in self.rows)

    def first_open(self, room, a, b):
        return next((t for t in range(a, b + 1, STEP) if self.open_at(room, t)), None)

    def hits(self, room, a, b):
        return any(e["room"] == room and overlap(e["from"], self.stop(e), a, b) for e in self.rows)


class Scorer:
    def __init__(self, cfg, truth, valves, lo, hi):
        self.cfg, self.truth, self.valves, self.lo, self.hi = cfg, truth, valves, lo, hi
        self.tz = ZoneInfo(cfg["timezone"])
        last = datetime.fromtimestamp(hi / 1000, self.tz).date()
        first_hold = last - timedelta(days=cfg["holdout_days"] - 1)
        self.holdout_from = int(datetime(first_hold.year, first_hold.month, first_hold.day, tzinfo=self.tz).timestamp() * 1000)
        self.splits = {"all": (lo, hi), "train": (lo, self.holdout_from), "holdout": (self.holdout_from, hi)}

    def day(self, ms):
        return datetime.fromtimestamp(ms / 1000, self.tz).strftime("%m-%d")

    def valve_minutes(self, room, a, b):
        series = self.valves.get(room, [])
        total, idx = 0.0, 0
        for t in range(int(a // MIN * MIN), int(b), MIN):
            while idx + 1 < len(series) and series[idx + 1][0] <= t:
                idx += 1
            if series and series[idx][0] <= t:
                total += series[idx][1] / 100.0
        return total

    def score(self, eps, lo, hi):
        t, cfg = self.truth, self.cfg
        absent = clip(t["absences"]["negative"], lo, hi)
        hours = sum(b - a for a, b in absent) / (60 * MIN)
        mine = [e for e in eps.rows if lo <= e["from"] < hi and e["room"] in cfg["rooms"]]
        in_abs = [e for e in mine if any(a <= e["from"] < b for a, b in absent)]
        negs = [n for n in t["negatives"] if lo <= n["from"] < hi and n["room"] in cfg["rooms"]]
        neg_hit = [n for n in negs if eps.hits(n["room"], n["from"], n["to"])]
        neg_eps = [e for e in mine if any(n["room"] == e["room"] and overlap(e["from"], eps.stop(e), n["from"], n["to"]) for n in negs)]
        false_eps = {id(e): e for e in in_abs + neg_eps}.values()
        pos = [p for p in t["positives"] if lo <= p["from"] < hi and p["room"] in cfg["rooms"]]
        h = cfg["hit"]
        res = []
        for p in pos:
            after = h["soft_after_min"] if p["soft"] else h["after_min"]
            first = eps.first_open(p["room"], p["from"] - h["before_min"] * MIN, p["from"] + after * MIN)
            span = range(p["from"], max(p["to"], p["from"] + MIN), MIN)
            cov = sum(eps.open_at(p["room"], x) for x in span) / len(span)
            res.append({"room": p["room"], "source": p["source"], "soft": p["soft"], "hit": first is not None, "delay_min": None if first is None else max(0, first - p["from"]) / MIN, "coverage": cov})
        hit = [r for r in res if r["hit"]]
        delays = sorted(r["delay_min"] for r in hit)
        out = {
            "opens": len(mine),
            "frost_min": sum((eps.stop(e) - e["from"]) / MIN for e in mine),
            "absence_hours": hours,
            "false_in_absence": len(in_abs),
            "false_per_absence_hour": len(in_abs) / hours if hours else None,
            "neg_total": len(negs),
            "neg_hit": len(neg_hit),
            "false_eps": len(false_eps),
            "false_off_min": sum((eps.stop(e) - e["from"]) / MIN for e in false_eps),
            "false_valve_min": sum(self.valve_minutes(e["room"], e["from"], eps.stop(e)) for e in false_eps),
            "pos_total": len(pos),
            "pos_hit": len(hit),
            "pos_hard_total": sum(not r["soft"] for r in res),
            "pos_hard_hit": sum(r["hit"] and not r["soft"] for r in res),
            "delay_median_min": median(delays) if delays else None,
            "delay_max_min": max(delays) if delays else None,
            "pos_coverage": sum(r["coverage"] for r in res) / len(res) if res else None,
            "positives": res,
        }
        return out

    def days(self, eps, floor=0):
        out = {}
        d = self.lo
        while d < self.hi:
            key = self.day(d)
            local = datetime.fromtimestamp(d / 1000, self.tz)
            nxt = int((datetime(local.year, local.month, local.day, tzinfo=self.tz) + timedelta(days=1)).timestamp() * 1000)
            lo, hi = max(self.lo, floor, int(datetime(local.year, local.month, local.day, tzinfo=self.tz).timestamp() * 1000)), max(min(self.hi, nxt), floor)
            s = self.score(eps, lo, hi)
            out[key] = {k: s[k] for k in ("opens", "frost_min", "absence_hours", "false_in_absence", "neg_hit", "false_off_min", "pos_total", "pos_hit")}
            d = nxt
        return out

    def run(self, eps, since=None):
        floor = since or 0
        return {"splits": {n: self.score(eps, max(a, floor), max(b, floor)) for n, (a, b) in self.splits.items()}, "days": self.days(eps, floor)}


class Replays:
    def __init__(self, cfg, dump, truth, lo, hi):
        self.cfg, self.dump, self.truth, self.lo, self.hi = cfg, dump, truth, lo, hi
        self.work = Path(cfg["work"])
        self.runs = self.work / "runs"
        self.runs.mkdir(exist_ok=True)
        self.away, self.fresh = {}, {}
        for mode, key, fkey in [("oracle", "away", None), ("signal_gate", "signal_gate", None), ("heatd", "heatd", "heatd_fresh")] + [(n, n, None) for n in cfg["gates"]]:
            for store, name, k in ((self.away, "away", key), (self.fresh, "fresh", fkey)):
                if k:
                    path = self.runs / f"{name}_{mode}.csv"
                    path.write_text("from_ms,to_ms\n" + "".join(f"{a},{b}\n" for a, b in truth["absences"][k]))
                    store[mode] = path

    def env(self, v, out):
        e = dict(os.environ)
        e.update({"HEATD_AIRWIN_DUMP": str(self.dump.dir), "HEATD_AIRWIN_FROM": stamp(self.lo), "HEATD_AIRWIN_TO": stamp(self.hi), "HEATD_AIRWIN_EPISODES": str(out)})
        if v["mode"] == "v3":
            e["HEATD_AIRWIN_LEGACY"] = "1"
        else:
            e["HEATD_AIRWIN_ENGINE"] = v.get("engine", "physics")
        if v.get("away"):
            e["HEATD_AIRWIN_AWAY"] = str(self.away[v["away"]])
            if v["away"] in self.fresh:
                e["HEATD_AIRWIN_FRESH"] = str(self.fresh[v["away"]])
        if v.get("set"):
            e["HEATD_AIRWIN_SET"] = ",".join(f"{k}={x}" for k, x in v["set"].items())
        if v.get("tables"):
            e["HEATD_AIRWIN_TABLES"] = v["tables"]
        return e

    def key(self, v):
        blob = json.dumps([v, stamp(self.lo), stamp(self.hi), (self.dump.dir / "air.csv").stat().st_size, (self.dump.dir / "trv.csv").stat().st_size, self.away[v["away"]].read_text() if v.get("away") else ""] + ([self.fresh[v["away"]].read_text()] if v.get("away") in self.fresh else []), sort_keys=True)
        return hashlib.sha1(blob.encode()).hexdigest()[:12]

    def chunks(self):
        edge = self.cfg["bundle_edge_utc"]
        names = sorted(p.name for p in Path(self.cfg["bundles_dir"]).iterdir()) if self.cfg["bundles_dir"] else []
        if not names:
            return [(self.lo, self.hi, None)]
        day0 = utc_ms(stamp(self.lo)[:10] + f"T{edge}")
        cuts = [self.lo] + [t for t in range(day0, self.hi, DAY) if t > self.lo] + [self.hi]
        out = []
        for a, b in zip(cuts, cuts[1:]):
            tag = datetime.fromtimestamp(a / 1000, timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            pick = max((n for n in names if n <= tag), default=names[0])
            out.append((a, b, Path(self.cfg["bundles_dir"]) / pick))
        return out

    def merge_chunks(self, v, out):
        rows = []
        for a, b, _ in self.chunks():
            part = self.runs / f"{v['name']}.{a}.csv"
            for r in csv.DictReader(open(part)):
                rows.append([r["room"], r["from_ms"], r["to_ms"] or str(b), r["source"]])
        with open(out, "w", newline="") as f:
            w = csv.writer(f)
            w.writerow(["room", "from_ms", "to_ms", "source"])
            w.writerows(rows)

    def jobs(self, v):
        out = self.runs / f"{v['name']}.csv"
        marker = self.runs / f"{v['name']}.key"
        key = self.key(v) + (hashlib.sha1(str(self.chunks()).encode()).hexdigest()[:6])
        if out.exists() and marker.exists() and marker.read_text() == key and not self.cfg["rebuild"]:
            return []
        out.unlink(missing_ok=True)
        jobs = []
        for a, b, bundle in self.chunks():
            part = self.runs / f"{v['name']}.{a}.csv"
            e = self.env(v, part)
            e.update({"HEATD_AIRWIN_FROM": stamp(a), "HEATD_AIRWIN_TO": stamp(b)})
            if bundle:
                e["HEATD_AIRWIN_BUNDLE"] = str(bundle)
            jobs.append({"v": v, "env": e, "part": part, "log": self.runs / f"{v['name']}.{a}.log", "out": out, "marker": marker, "key": key})
        return jobs

    def run_all(self, variants):
        pending = [j for v in variants for j in self.jobs(v)]
        remaining = {}
        for j in pending:
            remaining[j["v"]["name"]] = remaining.get(j["v"]["name"], 0) + 1
        active = []
        while pending or active:
            while pending and len(active) < self.cfg["parallel"]:
                j = pending.pop(0)
                active.append((subprocess.Popen(["cargo", "test", "-p", "heatd", "replay_fusion", "--", "--ignored", "--nocapture"], cwd=REPO, env=j["env"], stdout=open(j["log"], "w"), stderr=subprocess.STDOUT), j))
            for proc, j in list(active):
                if proc.poll() is None:
                    continue
                if proc.returncode != 0 or not j["part"].exists():
                    raise SystemExit(f"replay {j['v']['name']} failed, see {j['log']}")
                active.remove((proc, j))
                remaining[j["v"]["name"]] -= 1
                if remaining[j["v"]["name"]] == 0:
                    self.merge_chunks(j["v"], j["out"])
                    j["marker"].write_text(j["key"])
            if active:
                active[0][0].wait()

    def live(self, lake, v):
        kinds = (("window_shadow",) if v["kind"] == "live_shadow" else ("window_open", "window_close")) + ("startup",)
        ev = lake.rows(f"select {MS}, kind, detail from {lake.view('events')} where kind in ({','.join(repr(k) for k in kinds)}) order by ts")
        rows, open_ = [], {}
        for ms, kind, d in ev:
            d = json.loads(d) if d else {}
            room, src = d.get("room"), d.get("source", "")
            if ms < self.lo or ms > self.hi or src == "manual":
                continue
            if kind == "window_shadow" and d.get("detector", "fusion") != v.get("detector", "fusion"):
                continue
            if kind == "startup":
                for e in open_.values():
                    e["to"] = ms
                open_.clear()
                continue
            opening = d.get("state") == "open" if kind == "window_shadow" else kind == "window_open"
            if opening:
                if room in open_:
                    open_.pop(room)["to"] = ms
                open_[room] = {"room": room, "from": ms, "to": None, "source": src or "shadow"}
                rows.append(open_[room])
            elif room in open_:
                open_.pop(room)["to"] = ms
        return Episodes(rows, self.hi)


def since_ms(cfg, v):
    since = v.get("since") or (cfg["shadow_since"] if v["kind"] == "live_shadow" else None)
    return utc_ms(since) if since else None


def fidelity(live, replay, tol_min, rooms, since):
    tol = tol_min * MIN
    out = {}
    for room in rooms + ["all"]:
        a = [e for e in live.rows if room in ("all", e["room"]) and e["from"] >= since]
        b = [e for e in replay.rows if room in ("all", e["room"]) and e["from"] >= since]
        left, shifts, matched = list(b), [], 0
        for e in a:
            cand = [x for x in left if x["room"] == e["room"] and abs(x["from"] - e["from"]) <= tol]
            if cand:
                best = min(cand, key=lambda x: abs(x["from"] - e["from"]))
                left.remove(best)
                shifts.append(abs(best["from"] - e["from"]) / MIN)
                matched += 1
        mins = lambda eps, src: {(e["room"], t) for e in eps for t in range(e["from"] // MIN, src.stop(e) // MIN)}
        ma, mb = mins(a, live), mins(b, replay)
        out[room] = {"live": len(a), "replay": len(b), "matched": matched, "recall": matched / len(a) if a else None, "precision": matched / len(b) if b else None, "shift_median_min": median(shifts) if shifts else None, "minute_jaccard": len(ma & mb) / len(ma | mb) if ma | mb else None}
    return out


def span_min(a, b):
    return sum(max(0, min(x1, y1) - max(x0, y0)) for x0, x1 in a for y0, y1 in b) / MIN


def gate_stats(truth, spans, splits):
    ab, out = truth["absences"], {}
    for n, (lo, hi) in splits.items():
        g = clip(spans, lo, hi)
        neg, away = clip(ab["negative"], lo, hi), clip(ab["away"], lo, hi)
        pos = [(p["from"], p["to"]) for p in truth["positives"] if lo <= p["from"] < hi]
        out[n] = {"gate_h": span_min(g, [(lo, hi)]) / 60, "neg_covered": span_min(g, neg) / max(span_min(neg, [(lo, hi)]), 1e-9), "stale_h": (span_min(g, [(lo, hi)]) - span_min(g, away)) / 60, "pos_gate_min": span_min(g, pos)}
    return out


def fmt(x, nd=2):
    if x is None:
        return "-"
    return f"{x:.{nd}f}" if isinstance(x, float) else str(x)


def report(results, fid, truth, scorer, path, cfg):
    names = list(results)
    prod = cfg["production_baseline"]
    mark = lambda n: n + " *" if n.split(" vs ")[0].endswith(f"_{prod}") or n in ("v3_logged", "fusion_logged_shadow") else n
    since = {v["name"]: since_ms(cfg, v) for v in cfg["variants"] if since_ms(cfg, v)}
    lines = ["# Window benchmark baseline", "", f"`*` production-faithful: logged production events and replays with the `{prod}` away gate (what heatd knew from logged decisions, incl. fresh flag); other gates are what-if.", "", ("scored only from: " + ", ".join(f"{n} {stamp(t)} UTC" for n, t in since.items()) + "" if since else ""), "", f"range {stamp(scorer.lo)} .. {stamp(scorer.hi)} UTC, holdout from {stamp(scorer.holdout_from)} UTC", ""]
    ab = truth["absences"]
    lines += [f"labels: absences {len(ab['negative'])} ({sum(b - a for a, b in ab['negative']) / (60 * MIN):.1f} h padded), user negatives {len(truth['negatives'])}, positives {len(truth['positives'])} (hard {sum(not p['soft'] for p in truth['positives'])}), dropped outside range {len(truth['dropped']['negatives'])} neg / {len(truth['dropped']['positives'])} pos", ""]
    cols = [("opens", "opens"), ("frost_min", "frost min"), ("absence_hours", "abs h"), ("false_in_absence", "false in abs"), ("false_per_absence_hour", "false/abs h"), ("neg_hit", "neg hit"), ("neg_total", "neg"), ("pos_hit", "pos hit"), ("pos_total", "pos"), ("pos_hard_hit", "hard hit"), ("pos_hard_total", "hard"), ("delay_median_min", "delay med"), ("pos_coverage", "pos cov"), ("false_off_min", "false off min"), ("false_valve_min", "false valve min")]
    for split in ("all", "train", "holdout"):
        lines += [f"## {split}", "", "| variant | " + " | ".join(c[1] for c in cols) + " |", "|" + "---|" * (len(cols) + 1)]
        for n in names:
            s = results[n]["splits"][split]
            lines.append(f"| {mark(n)} | " + " | ".join(fmt(s[c[0]], 1 if c[0] in ("frost_min", "false_off_min", "false_valve_min", "absence_hours") else 2) for c in cols) + " |")
        lines.append("")
    gated = [n for n in names if "gate" in results[n]]
    for split in ("all", "train", "holdout"):
        lines += [f"## gate quality {split} (neg covered = share of padded absence minutes inside the gate, stale h = gate hours outside any absence, pos gate min = gate minutes inside positive label spans)", "", "| variant | gate h | neg covered | stale h | pos gate min |", "|---|---|---|---|---|"]
        lines += [f"| {mark(n)} | {fmt(results[n]['gate'][split]['gate_h'], 1)} | {fmt(results[n]['gate'][split]['neg_covered'])} | {fmt(results[n]['gate'][split]['stale_h'], 1)} | {fmt(results[n]['gate'][split]['pos_gate_min'], 1)} |" for n in gated] + [""]
    lines += ["## replay fidelity (v3 replay vs logged v3, start within tolerance)", "", "| variant | scope | live | replay | matched | recall | precision | shift med min | minute jaccard |", "|---|---|---|---|---|---|---|---|---|"]
    for n, f in fid.items():
        for room, x in f.items():
            lines.append(f"| {mark(n)} | {room} | {x['live']} | {x['replay']} | {x['matched']} | {fmt(x['recall'])} | {fmt(x['precision'])} | {fmt(x['shift_median_min'], 1)} | {fmt(x['minute_jaccard'])} |")
    lines += ["", "## per day (false in abs / neg hit / opens / frost min / pos hit of total)", "", "| day | abs h | " + " | ".join(mark(n) for n in names) + " |", "|" + "---|" * (len(names) + 2)]
    for day in next(iter(results.values()))["days"]:
        cells = []
        for n in names:
            d = results[n]["days"][day]
            cells.append(f"{d['false_in_absence']}/{d['neg_hit']}/{d['opens']}/{d['frost_min']:.0f}/{d['pos_hit']} of {d['pos_total']}")
        lines.append(f"| {day} | {next(iter(results.values()))['days'][day]['absence_hours']:.1f} | " + " | ".join(cells) + " |")
    lines += ["", "## positives (all splits)", "", "| variant | room | source | soft | hit | delay min | coverage |", "|---|---|---|---|---|---|---|"]
    for n in names:
        for p in results[n]["splits"]["all"]["positives"]:
            lines.append(f"| {mark(n)} | {p['room']} | {p['source']} | {p['soft']} | {p['hit']} | {fmt(p['delay_min'], 1)} | {fmt(p['coverage'])} |")
    Path(path).write_text("\n".join(lines) + "\n", encoding="utf-8")


def run_winbench(path):
    cfg = merge(CONFIG, json.loads(Path(path).read_text(encoding="utf-8")))
    work = Path(cfg["work"])
    names = [v["name"] for v in cfg["variants"]]
    assert len(set(names)) == len(names), "variant names must be unique"
    work.mkdir(parents=True, exist_ok=True)
    lake = Lake(cfg["lake"])
    dump = Dump(cfg, lake)
    if cfg["rebuild"] or not (dump.dir / "trv.csv").exists():
        dump.build()
    lo = utc_ms(cfg["from"])
    hi = utc_ms(cfg["to"]) if cfg["to"] else dump.bounds() // MIN * MIN - MIN
    truth = Truth(cfg, lake, lo, hi).build()
    (work / "labels.json").write_text(json.dumps(truth, indent=1))
    replays = Replays(cfg, dump, truth, lo, hi)
    replays.run_all([v for v in cfg["variants"] if v["kind"] == "replay"])
    scorer = Scorer(cfg, truth, dump.valves(), lo, hi)
    results, eps, fid = {}, {}, {}
    for v in cfg["variants"]:
        eps[v["name"]] = replays.live(lake, v) if v["kind"].startswith("live") else Episodes.from_csv(Path(v["path"]) if v["kind"] == "episodes" else replays.runs / f"{v['name']}.csv", hi)
        results[v["name"]] = scorer.run(eps[v["name"]], since_ms(cfg, v))
    for v in cfg["variants"]:
        if v.get("away") in truth["absences"]:
            results[v["name"]]["gate"] = gate_stats(truth, truth["absences"][v["away"]], scorer.splits)
    for v in cfg["variants"]:
        if v.get("fidelity"):
            ref = next(x for x in cfg["variants"] if x["name"] == v["fidelity"])
            since = max(lo, utc_ms(cfg["shadow_since"])) if ref["kind"] == "live_shadow" and cfg["shadow_since"] else lo
            fid[f"{v['name']} vs {ref['name']}"] = fidelity(eps[ref["name"]], eps[v["name"]], cfg["match_min"], cfg["rooms"], since)
    (work / "results.json").write_text(json.dumps({"results": results, "fidelity": fid}, indent=1))
    report(results, fid, truth, scorer, work / "baseline.md", cfg)
    for n, r in results.items():
        s = r["splits"]
        print(n, {k: (round(s["all"][k], 2) if isinstance(s["all"][k], float) else s["all"][k]) for k in ("opens", "false_in_absence", "neg_hit", "pos_hit", "false_off_min")}, "holdout", {k: (round(s["holdout"][k], 2) if isinstance(s["holdout"][k], float) else s["holdout"][k]) for k in ("opens", "false_in_absence", "neg_hit", "pos_hit")})


if __name__ == "__main__":
    run_winbench(sys.argv[1])
