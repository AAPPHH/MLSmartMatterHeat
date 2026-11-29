import numpy as np
from heattrain.winlearn import age_since, ffill, lag, roll


def test_ffill_respects_stale():
    g = np.array([0, 60_000, 120_000, 600_000])
    out = ffill([30_000], [5.0], g, 100_000)
    assert np.isnan(out[0]) and out[1] == 5.0 and out[2] == 5.0 and np.isnan(out[3])


def test_lag_and_roll():
    x = np.arange(6, dtype=float)
    assert np.isnan(lag(x, 2)[1]) and lag(x, 2)[3] == 1.0
    assert roll(x, 3, np.nanmax)[4] == 4.0 and roll(x, 3, np.nanmean)[4] == 3.0


def test_age_since_counts_from_flag_start():
    flag = np.array([False, True, True, True, False, False])
    out = age_since(flag, 10)
    assert list(out[1:4]) == [0.0, 1.0, 2.0] and out[0] == 10.0
