import json

from heattrain.winbench import CONFIG, MIN, Episodes, Replays, Scorer, Truth, fidelity, gate_stats, merge, subtract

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


def test_since_clips_episodes_absences_and_labels():
    eps = Episodes([ep("bad", 150, 170), ep("bad", 510, 530), ep("kueche", 600, 620)], 1000 * MIN)
    s = scorer().run(eps, since=450 * MIN)["splits"]["all"]
    assert s["false_in_absence"] == 0 and s["absence_hours"] == 0
    assert s["neg_total"] == 1 and s["neg_hit"] == 1
    assert s["pos_total"] == 2 and s["opens"] == 2


class FakeLake:
    def __init__(self, rows):
        self.rows_ = rows

    def view(self, name):
        return name

    def rows(self, sql):
        return self.rows_


def test_live_closes_unclosed_open_on_reopen_and_startup():
    rows = [
        (10 * MIN, "window_open", json.dumps({"room": "bad", "source": "auto"})),
        (20 * MIN, "window_open", json.dumps({"room": "bad", "source": "auto"})),
        (30 * MIN, "startup", None),
        (40 * MIN, "window_open", json.dumps({"room": "kueche", "source": "auto"})),
        (50 * MIN, "window_close", json.dumps({"room": "kueche", "source": "auto"})),
    ]
    r = object.__new__(Replays)
    r.lo, r.hi = 0, 100 * MIN
    got = r.live(FakeLake(rows), {"kind": "live"}).rows
    assert [(e["room"], e["from"] // MIN, e["to"] // MIN) for e in got] == [("bad", 10, 20), ("bad", 20, 30), ("kueche", 40, 50)]


def test_live_shadow_keeps_only_the_events_of_its_own_detector():
    rows = [
        (10 * MIN, "window_shadow", json.dumps({"room": "bad", "state": "open", "detector": "v3_alt"})),
        (12 * MIN, "window_shadow", json.dumps({"room": "kueche", "state": "open"})),
        (20 * MIN, "window_shadow", json.dumps({"room": "bad", "state": "close", "detector": "v3_alt"})),
        (30 * MIN, "window_shadow", json.dumps({"room": "kueche", "state": "close"})),
    ]
    r = object.__new__(Replays)
    r.lo, r.hi = 0, 100 * MIN
    alt = r.live(FakeLake(rows), {"kind": "live_shadow", "detector": "v3_alt"}).rows
    fusion = r.live(FakeLake(rows), {"kind": "live_shadow"}).rows
    assert [(e["room"], e["from"] // MIN, e["to"] // MIN) for e in alt] == [("bad", 10, 20)]
    assert [(e["room"], e["from"] // MIN, e["to"] // MIN) for e in fusion] == [("kueche", 12, 30)]


def gate_events():
    return [(100 * MIN, "presence_leave", {}), (300 * MIN, "phone_presence", {"present": True}), (400 * MIN, "presence_arrive", {}), (500 * MIN, "phone_presence", {"present": False}), (520 * MIN, "watch_state", {"device": "w", "queued": False})]


def test_causal_gate_starts_after_guard_and_ends_when_the_phone_is_home():
    t = Truth(merge(CONFIG, {}), None, 0, 700 * MIN)
    assert t.causal_gate({"guard_min": 20}, gate_events(), 0, 700 * MIN) == [(120 * MIN, 300 * MIN)]
    assert t.causal_gate({"guard_min": 20, "hold_max_min": 100}, gate_events(), 0, 700 * MIN) == [(120 * MIN, 201 * MIN)]


def test_phone_gone_needs_silent_watch_and_a_leave_is_not_required():
    t = Truth(merge(CONFIG, {}), None, 0, 700 * MIN)
    spans = t.causal_gate({"phone_min": 10, "silent_min": 60}, gate_events(), 0, 700 * MIN)
    assert spans == [(510 * MIN, 520 * MIN), (580 * MIN, 700 * MIN)]
    assert t.causal_gate({"phone_min": 10, "silent_min": 60}, gate_events()[:4], 0, 700 * MIN) == [(510 * MIN, 700 * MIN)]


def test_gate_stats_counts_coverage_stale_hours_and_positive_overlap():
    truth = {"absences": {"negative": [[100 * MIN, 200 * MIN]], "away": [[90 * MIN, 200 * MIN]]}, "positives": [{"from": 150 * MIN, "to": 160 * MIN}]}
    s = gate_stats(truth, [(100 * MIN, 130 * MIN), (300 * MIN, 360 * MIN)], {"all": (0, 1000 * MIN)})["all"]
    assert abs(s["neg_covered"] - 0.3) < 1e-9 and abs(s["stale_h"] - 1.0) < 1e-9 and s["pos_gate_min"] == 0


def test_episodes_csv_is_read_with_open_end(tmp_path):
    path = tmp_path / "e.csv"
    path.write_text("room,from_ms,to_ms,source\nbad,1000,5000,x\nkueche,2000,,x\n")
    eps = Episodes.from_csv(path, 9000)
    assert eps.open_at("bad", 1000) and not eps.open_at("bad", 5000)
    assert eps.open_at("kueche", 8000)
