import numpy as np
import pandas as pd
from heattrain.trvair import CONFIG, MIN_MS, Drop1k, Ridge, Truth, abs_humidity, dedupe, drop_signal, ema, rebound_close, stall_close, shift


def series(values, step=5):
    return pd.Series(values, index=pd.date_range("2026-12-01", periods=len(values), freq=f"{step}min", tz="UTC"))


def test_ema_converges_to_a_constant_input_and_is_causal():
    x = np.r_[np.zeros(50), np.full(400, 10.0)]
    y = ema(x, 30.0)
    assert abs(y[-1] - 10.0) < 1e-3 and np.all(y[:50] == 0)
    assert np.all(np.diff(y[50:]) >= 0)


def test_shift_delays_the_signal():
    assert list(shift([1, 2, 3, 4], 2)) == [1, 1, 1, 2]


def test_ridge_recovers_a_linear_relation():
    rng = np.random.default_rng(0)
    X = rng.normal(size=(500, 3))
    y = 2.0 + X @ np.array([1.0, -0.5, 0.0])
    m = Ridge(0.001).fit(X, y)
    assert np.abs(m.predict(X) - y).max() < 0.05


def test_absolute_humidity_matches_a_known_point():
    assert abs(abs_humidity(20.0, 50.0) - 8.65) < 0.1


def test_dedupe_applies_the_refractory_period():
    t = pd.date_range("2026-12-01", periods=6, freq="20min", tz="UTC")
    assert len(dedupe(list(t), 30)) == 3 and len(dedupe(list(t), 5)) == 6


def test_drop_signal_fires_on_a_fall_but_not_on_a_flat_or_slow_cooling_series():
    flat = series(np.full(30, 20.0))
    fall = series(np.r_[np.full(15, 20.0), 19.4, 19.0, 18.8, np.full(12, 18.8)])
    slow = series(20.0 - 0.01 * np.arange(30))
    out = pd.Series(5.0, index=flat.index)
    assert drop_signal(flat, 4, 0.03, 20, out).max() < 0.01
    assert drop_signal(fall, 4, 0.03, 20, out).max() > 1.0
    assert drop_signal(slow, 4, 0.03, 20, out).max() < 0.1


def test_rebound_close_finds_the_recovery_and_caps_at_the_maximum():
    e = series(np.r_[20.0, 19.5, 19.0, 18.8, 18.8, 19.2, 19.6, 20.0, 20.0, 20.0])
    t0 = e.index[0]
    assert rebound_close(e, t0, 0.3, 5, 90) == 25.0
    assert rebound_close(series(np.linspace(20, 18, 10)), t0, 0.3, 5, 90) == 90.0


def test_stall_close_waits_for_the_series_to_stop_making_new_lows():
    e = series(np.r_[20.0, 19.5, 19.0, 18.5, 18.5, 18.6, 18.6, 18.6, 18.6, 18.6])
    assert stall_close(e, e.index[0], 10, 5, 90) == 25.0


def test_label_rule_needs_a_temperature_drop_and_humidity_alone_is_not_enough():
    t = Truth.__new__(Truth)
    t.cfg = CONFIG
    t5, corr = t.crit("kueche", np.array([0.6, 0.3, 0.1, 0.3]), np.array([0.0, 2.0, 3.0, 0.5]), np.array([np.nan] * 4), np.array([np.nan] * 4))
    assert list(t5 | corr) == [True, True, False, False]


def test_pooled_burst_bias_is_the_weighted_mean_of_absolute_group_biases():
    from heattrain.trvair import Estimator
    idx = pd.date_range("2026-12-01", periods=8, freq="5min", tz="UTC")
    s = pd.DataFrame({"room": ["a"] * 4 + ["b"] * 4, "head": 1, "air": 20.0, "burst_max": 50.0}, index=idx)
    est = {"raw": np.full(8, 21.0), "m": np.r_[np.full(4, 21.0), np.full(4, 19.0)]}
    t = Estimator(CONFIG).score(s, est, np.ones(8, bool), ["room"])
    m = t[(t.model == "m") & (t.group == "all")].iloc[0]
    assert abs(m.abs_bias_burst_k - 1.0) < 1e-9 and abs(m.bias_burst) < 1e-9


def drop1k_run(room, samples, minutes, out=5.0, prefill=30):
    d = Drop1k(CONFIG, room)
    for m in range(prefill):
        d.push(m * MIN_MS, 20.0)
    events = []
    for m in range(prefill, prefill + minutes + 1):
        v = samples.get(m - prefill)
        if v is not None:
            d.push(m * MIN_MS, v)
        e = d.step(m * MIN_MS, out)
        if e:
            events.append((m - prefill, e["state"]))
    return events


def test_drop1k_opens_on_a_1_44_kelvin_drop_and_ignores_a_0_8_kelvin_one():
    ramp = lambda total: {k: 20.0 - total * k / 12 for k in range(1, 13)}
    assert [e[1] for e in drop1k_run("wohnzimmer", ramp(1.44), 12)] == ["open"]
    assert drop1k_run("wohnzimmer", ramp(0.8), 12) == []


def test_drop1k_threshold_includes_the_outdoor_decay_term():
    ramp = lambda total: {k: 20.0 - total * k / 10 for k in range(1, 11)}
    assert (len(drop1k_run("wohnzimmer", ramp(1.10), 10)), len(drop1k_run("wohnzimmer", ramp(1.20), 10))) == (0, 1)


def test_drop1k_opens_on_sparse_samples_whose_pre_drop_level_is_outside_the_lookback():
    ev = drop1k_run("wohnzimmer", {12: 19.5, 18: 19.0, 24: 18.8}, 24)
    assert ev == [(24, "open")]


def test_drop1k_skips_when_the_outdoor_temperature_is_missing_and_when_the_last_sample_is_stale():
    ramp = {k: 20.0 - 0.12 * k for k in range(1, 13)}
    assert drop1k_run("wohnzimmer", ramp, 12, out=float("nan")) == []
    assert drop1k_run("wohnzimmer", {1: 18.0}, 12) == [(1, "open")]
    assert drop1k_run("wohnzimmer", {1: 18.0}, 12, prefill=0) == []


def test_drop1k_closes_after_the_per_room_duration_and_respects_the_refractory_period():
    ramp = {k: 20.0 - 0.12 * k for k in range(1, 13)}
    ramp.update({k: 18.56 for k in range(13, 61)})
    got = {r: drop1k_run(r, ramp, 60) for r in ("kueche", "wohnzimmer", "schlafzimmer")}
    open_at = got["kueche"][0][0]
    assert [e[1] for e in got["kueche"]] == ["open", "close"] and got["kueche"][1][0] - open_at == 12
    assert got["wohnzimmer"][1][0] - open_at == 20
    assert got["schlafzimmer"][1][0] - open_at == 30
    again = {k: 20.0 - 0.12 * k for k in range(1, 13)}
    again.update({k: 18.56 for k in range(13, 25)})
    again.update({25 + k: 18.56 - 0.12 * (k + 1) for k in range(12)})
    assert [e[1] for e in drop1k_run("kueche", again, 60)].count("open") == 1


def test_drop1k_does_not_open_on_a_stale_last_sample_even_though_the_drop_would_fire():
    d = Drop1k(CONFIG, "wohnzimmer")
    for m in range(30):
        d.push(m * MIN_MS, 20.0)
    d.push(30 * MIN_MS, 18.0)
    assert d.step(40 * MIN_MS, 5.0) is None
    assert d.step(31 * MIN_MS, 5.0)["state"] == "open"


def test_drop1k_does_not_close_while_the_outdoor_temperature_is_missing():
    d = Drop1k(CONFIG, "kueche")
    for m in range(30):
        d.push(m * MIN_MS, 20.0)
    d.push(30 * MIN_MS, 18.0)
    assert d.step(30 * MIN_MS, 5.0)["state"] == "open"
    assert d.step(60 * MIN_MS, float("nan")) is None
    assert d.step(61 * MIN_MS, 5.0)["state"] == "close"
