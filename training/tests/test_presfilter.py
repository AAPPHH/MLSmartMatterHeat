import csv
import numpy as np
import pytest
from heattrain.presfilter import EXPORT as EXPORT_CFG, MIN, PRESFILTER, Clock, Dump, PyFilter, W, feed, fit, labels, sleep_episodes

DAY = 1440 * MIN
T0 = 1_700_000_000_000 // DAY * DAY
CFG = dict(PRESFILTER, fit_from="2023-11-14T00:00:00+00:00", fit_to="2023-11-24T00:00:00+00:00", timezone="UTC", temper_grid=[1.0], exit_grid=[1.0, 0.01], l2_grid=[100.0], cv_folds=2, eval_every=30)


def write_dump(path, days=10):
    rows, truth, phone = [], [], []
    for d in range(days):
        base = T0 + d * DAY
        weekday = d % 7 < 5
        away = (base + 8 * 60 * MIN, base + 15 * 60 * MIN) if weekday else None
        if away:
            truth.append(away)
        for m in range(0, 1440, 10):
            t = base + m * MIN
            asleep = m < 6 * 60 or m >= 22 * 60
            if away and away[0] <= t < away[1]:
                continue
            rows.append(("W", t, t, 0, "still" if asleep else "moving", "doze" if asleep else "normal", int(asleep)))
        if d >= days // 2:
            for m in range(1440):
                t = base + m * MIN
                if not (away and away[0] <= t < away[1]):
                    phone.append(("P", t, 0, 0, "", "", ""))
        if away:
            for t in range(away[0], away[1], 30 * MIN):
                rows.append(("W", away[1] + 30000, t, 1, "still", "doze", 0))
    rows += phone
    rows.sort(key=lambda r: (r[1], r[0]))
    path.mkdir(exist_ok=True)
    with open(path / "rows.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["kind", "t", "ts", "away", "motion", "power", "bedtime"])
        w.writerows(rows)
    with open(path / "truth.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(["start", "end"])
        w.writerows(truth)


@pytest.fixture(scope="module")
def fitted(tmp_path_factory):
    path = tmp_path_factory.mktemp("presfilter")
    write_dump(path)
    model, report = fit(path, CFG)
    return path, model, report


def test_labels_cover_away_and_sleep_without_overlap(fitted):
    path, _, _ = fitted
    dump = Dump(path)
    lo = T0 // MIN
    lab = labels(dump, lo, lo + 10 * 1440, CFG)
    assert (lab == W).sum() > 0
    assert set(np.unique(lab)) == {0, 1, 2}
    assert all(b - a <= CFG["sleep_cap_min"] * MIN for a, b in sleep_episodes(dump.rows, CFG))


def test_fitted_model_has_calibrated_tables(fitted):
    _, model, _ = fitted
    for s in "012":
        assert set(model["trans"][s]) == {d for d in "012" if d != s}
    assert all(abs(sum(row) - 1.0) < 1e-9 for day in model["prior"] for row in day)
    lr = np.array(model["contact"]["lr"])
    assert np.all(np.diff(lr) >= -1e-9) and lr.max() <= CFG["contact_max_lr"] + 1e-9
    assert model["contact"]["phone_minutes"] > 0
    assert model["phone"]["hold_min"] == 20.0


def replay(model, dump, clock, minutes, sight_every=1):
    f = PyFilter(model, clock)
    events = feed(dump, sight_every)
    out, k = {}, 0
    for minute in minutes:
        while k < len(events) and events[k][0] <= minute * MIN:
            t, kind, r = events[k]
            f.watch(r["ts"], t, r) if kind == 0 else f.phone(t)
            k += 1
        out[minute] = f.posterior(minute * MIN)
    return out


def test_filter_never_flags_a_home_phone_day_even_with_sparse_sightings(fitted):
    path, model, _ = fitted
    dump = Dump(path)
    lo = T0 // MIN
    weekend = lo + 5 * 1440 + 12 * 60
    for every in (1, 15, 19):
        post = replay(model, dump, Clock("UTC"), [weekend], every)
        assert post[weekend][W] < 0.5, every


def test_carry_keeps_a_long_absence_away_beyond_the_lookback(fitted):
    path, model, _ = fitted
    dump = Dump(path)
    dump.rows = [r for r in dump.rows if r["t"] < T0 + 7 * DAY + 9 * 60 * MIN]
    dump.phone = [t for t in dump.phone if t < T0 + 7 * DAY + 9 * 60 * MIN]
    lo = T0 // MIN
    f = PyFilter(model, Clock("UTC"))
    for r in dump.rows:
        f.watch(r["ts"], r["t"], r)
    for t in dump.phone:
        f.phone(t)
    away = [f.posterior((lo + 7 * 1440 + 9 * 60 + h * 60) * MIN)[W] for h in (6, 20, 40, 70)]
    assert away[-1] >= away[1] - 1e-6 and away[-1] > 0.5, away


def test_export_builds_the_dump_and_the_phone_gap_truth_from_a_lake(tmp_path):
    import json
    import pyarrow as pa
    from heattrain.presfilter import export_dump
    base = 1_790_000_000_000
    ev = []
    for m in range(0, 600, 10):
        gone = 200 <= m < 320
        if not gone:
            ev.append((base + m * MIN, "watch_state", {"away": False, "motion": "still", "power": "doze", "bedtime": False, "received_ts": (base + m * MIN) * 1000}))
    ev.append((base + 330 * MIN, "watch_state", {"away": True, "motion": "still", "power": "normal", "received_ts": (base + 340 * MIN) * 1000}))
    ev += [(base, "phone_presence", {"present": True}), (base + 220 * MIN, "phone_presence", {"present": False}), (base + 340 * MIN, "phone_presence", {"present": True})]
    ev.sort(key=lambda e: e[0])
    table = pa.table({"ts": pa.array([e[0] * 1000 for e in ev], pa.timestamp("us", tz="UTC")), "kind": [e[1] for e in ev], "detail": [json.dumps(e[2]) for e in ev]})
    raw = tmp_path / "lake" / "raw" / "events"
    raw.mkdir(parents=True)
    with open(raw / "a.arrows", "wb") as f, pa.ipc.new_stream(f, table.schema) as w:
        w.write_table(table)
    labels_path = tmp_path / "labels.json"
    labels_path.write_text(json.dumps({"absences": {"away": []}}))
    info = export_dump(tmp_path / "lake", labels_path, tmp_path / "out", dict(EXPORT_CFG, since="2026-09-01T00:00:00+00:00"))
    assert info["truth"] == 1
    dump = Dump(tmp_path / "out")
    start, end = dump.truth[0]
    assert start == base + 200 * MIN and end == base + 340 * MIN
    assert len(dump.phone) > 300 and len(dump.rows) > 40
