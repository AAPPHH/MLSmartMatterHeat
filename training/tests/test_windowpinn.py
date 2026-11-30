import numpy as np
import pytest

pytest.importorskip("torch")

from heattrain.windowpinn import PINN, Detector, Grid, ffill, unit, veto
from heattrain.winbench import MIN, merge, CONFIG


def test_ffill_keeps_last_value_and_age():
    ms = np.array([0, 2 * MIN])
    v, age = ffill(ms, np.array([1.0, 3.0]), 0, 5)
    assert v.tolist() == [1.0, 1.0, 3.0, 3.0, 3.0]
    assert age.tolist() == [0, 1, 0, 1, 2]


def test_unit_scales_only_hundredths():
    assert unit(np.array([18.5, 1850.0])).tolist() == [18.5, 18.5]


class G:
    n = 100
    m0 = 0
    t = np.arange(100) * MIN


def det(away=()):
    return Detector(merge(CONFIG, {"pinn": PINN}), G, list(away))


def test_detector_confirms_holds_and_closes():
    z = np.zeros((100, 4))
    z[10:40, 1] = 9.0
    rows = det().run(z, np.full(4, 5.0), 0, 100 * MIN)
    assert [(r[0], r[1] // MIN) for r in rows] == [("schlafzimmer", 12)]
    assert rows[0][2] // MIN >= 40


def test_detector_ignores_short_spikes_and_away():
    z = np.zeros((100, 4))
    z[10:12, 0] = 9.0
    z[50:70, 2] = 9.0
    rows = det().run(z, np.full(4, 5.0), 0, 100 * MIN)
    assert [(r[0], r[1] // MIN) for r in rows] == [("bad", 52)]
    assert det([(40 * MIN, 80 * MIN)]).run(z, np.full(4, 5.0), 0, 100 * MIN) == []


def test_veto_keeps_only_episodes_with_residual_support():
    z = np.zeros((100, 4))
    z[28:32, 3] = 9.0
    rows = [["kueche", 30 * MIN, 50 * MIN], ["kueche", 70 * MIN, 90 * MIN]]
    assert veto(rows, z, G, np.full(4, 5.0), 15, 5) == [rows[0]]
