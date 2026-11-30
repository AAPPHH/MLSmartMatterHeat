import csv
import numpy as np
import pytest
from heattrain.presfilter import MIN, PRESFILTER, Clock, Dump, Reference, W, fit, labels, sleep_episodes, stream

DAY = 1440 * MIN
T0 = 1_700_000_000_000 // DAY * DAY
CFG = dict(PRESFILTER, fit_from="2023-11-14T00:00:00+00:00", fit_to="2023-11-24T00:00:00+00:00", timezone="UTC", temper_grid=[1.0], exit_grid=[1.0, 0.01], l2_grid=[100.0], cv_folds=2)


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
    p = np.array(model["silence_phone"]["p"])
    assert np.all(np.diff(p[:, 2] / p[:, :2].max(1))[1:] >= -1e-9)
    assert model["silence_phone"]["phone_minutes"] > 0


def test_reference_matches_the_streaming_filter_and_never_flags_a_home_phone_day(fitted):
    path, model, _ = fitted
    dump = Dump(path)
    clock = Clock("UTC")
    lo = T0 // MIN
    post = stream(model, np.zeros(10 * 1440, dtype=int), lo, dump, clock)
    ref = Reference(model, clock)
    for minute in (7 * 1440 + 600, 8 * 1440 + 700):
        t = (lo + minute) * MIN
        assert np.allclose(ref.posterior(dump.rows, dump.phone, t), post[minute], atol=0.15)
    weekend = 5 * 1440 + 12 * 60
    assert post[weekend, W] < 0.5
