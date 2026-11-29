from heattrain.winbench import CONFIG, MIN, Episodes, Scorer, fidelity, merge, subtract

H = 60 * MIN


def ep(room, a, b):
    return {"room": room, "from": a * MIN, "to": None if b is None else b * MIN, "source": "auto"}


def truth():
    return {
        "absences": {"negative": [[100 * MIN, 400 * MIN]]},
        "negatives": [{"room": "bad", "from": 500 * MIN, "to": 520 * MIN, "source": "answer"}],
        "positives": [{"room": "kueche", "from": 600 * MIN, "to": 610 * MIN, "source": "confirmed", "soft": False}, {"room": "bad", "from": 700 * MIN, "to": 705 * MIN, "source": "confirmed", "soft": False}],
    }


def scorer():
    cfg = merge(CONFIG, {"holdout_days": 1})
    return Scorer(cfg, truth(), {"bad": [(0, 100.0)]}, 0, 1000 * MIN)


def test_subtract_cuts_the_middle_and_keeps_the_rest():
    assert subtract([(0, 10)], [(3, 5)]) == [(0, 3), (5, 10)]
    assert subtract([(0, 10)], [(0, 10)]) == []
    assert subtract([(0, 10)], [(20, 30)]) == [(0, 10)]


def test_scores_count_false_opens_in_absence_negative_hits_and_positives():
    eps = Episodes([ep("bad", 150, 170), ep("kueche", 300, 410), ep("bad", 510, 530), ep("kueche", 598, None)], 1000 * MIN)
    s = scorer().score(eps, 0, 1000 * MIN)
    assert s["false_in_absence"] == 2
    assert s["neg_hit"] == 1 and s["neg_total"] == 1
    assert s["pos_hit"] == 1 and s["pos_total"] == 2 and s["pos_hard_hit"] == 1
    assert s["positives"][0]["delay_min"] == 0.0
    assert s["false_off_min"] == 20 + 110 + 20
    assert s["false_valve_min"] == 20 + 20


def test_a_late_open_misses_the_positive():
    eps = Episodes([ep("kueche", 640, 650)], 1000 * MIN)
    s = scorer().score(eps, 0, 1000 * MIN)
    assert s["pos_hit"] == 0 and s["delay_median_min"] is None


def test_fidelity_matches_by_start_within_tolerance():
    live = Episodes([ep("bad", 10, 20), ep("bad", 100, 110), ep("kueche", 50, 60)], 1000 * MIN)
    replay = Episodes([ep("bad", 12, 22), ep("bad", 200, 210)], 1000 * MIN)
    out = fidelity(live, replay, 5, ["bad", "kueche"], 0)
    assert out["all"]["matched"] == 1 and out["all"]["live"] == 3 and out["all"]["replay"] == 2
    assert out["kueche"]["recall"] == 0.0
