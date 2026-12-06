import numpy as np
import pandas as pd
from heattrain.trvair import CONFIG, Ridge, Truth, abs_humidity, dedupe, drop_signal, ema, rebound_close, stall_close, shift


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
