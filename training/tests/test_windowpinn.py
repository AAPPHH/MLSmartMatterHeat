import numpy as np
import pytest

pytest.importorskip("torch")

from heattrain.windowpinn import PINN, Detector, Grid, ffill, unit, veto
from heattrain.winbench import MIN, merge, CONFIG


def test_ffill_keeps_last_value_and_age():
    ms = np.array([0, 2 * MIN])
    v, age = ffill(ms, np.array([1.0, 3.0]), 0, 5)
    assert np.isnan(v[0]) and v[1:].tolist() == [1.0, 1.0, 3.0, 3.0]
    assert age[1:].tolist() == [0, 1, 0, 1]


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


def test_flur_features_never_see_the_scored_room():
    g = Grid.__new__(Grid)
    g.n = 60
    rng = np.random.default_rng(0)
    g.T = 20 + rng.normal(size=(60, 4))
    g.To = np.zeros(60)
    base_ref, base_x = g.flurfeat()
    g.T = g.T.copy()
    g.T[:, 2] += 5.0
    ref, x = g.flurfeat()
    assert np.allclose(ref[:, 2], base_ref[:, 2])
    assert np.allclose(x[:, 2], base_x[:, 2])
    assert not np.allclose(x[:, 0], base_x[:, 0])


def test_ffill_stamps_a_sample_at_the_end_of_its_minute():
    v, _ = ffill(np.array([30_000]), np.array([7.0]), 0, 4)
    assert np.isnan(v[0]) and v[1] == 7.0
