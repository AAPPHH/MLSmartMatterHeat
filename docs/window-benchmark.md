# Window-open benchmark

Offline benchmark that scores competing window detectors against the same labels. Real lake extracts, label spans and results stay outside the repository (a working directory chosen in the config); only code and these rules are tracked.

## Usage

```
python -m heattrain winbench <config.json>
```

Run from `training/` (`uv run python -m heattrain winbench <config.json>`). The config is a JSON file merged over `CONFIG` in `training/src/heattrain/winbench.py`. Required keys: `lake` (copy of `data/raw` and `data/parquet`), `work` (output directory), `heatd_toml` (copy of the live config), `bundle` (a v3 bundle), `from` (UTC minute, `YYYY-MM-DDTHH:MM`). Optional: `gates`, `to`, `holdout_days` (5), `variants`, `today` (user statement for one local day), `confirmed` (user-confirmed episodes, `[room, from, to]` in UTC), `bundles_dir` (nightly bundles, one folder per version), `parallel`, `rebuild`.

Steps, all cached in `work`: (1) build the replay dump (`dump/*.csv`, `config.toml`, `bundle.json`) from the lake, raw Arrow segments cover days without Parquet; (2) build `labels.json`; (3) run every replay variant through `cargo test -p heatd replay_fusion -- --ignored` (one process per bundle day); (4) score; (5) write `results.json` and `baseline.md`.

Variants: `{"name", "kind": "replay", "mode": "v3"|"fusion", "engine": "learned"|"physics", "away": null|"signal_gate"|"heatd"|"oracle", "set": {key: number}, "tables": path, "fidelity": name of a logged variant}`. `set` maps to `HEATD_AIRWIN_SET`, `tables` to `HEATD_AIRWIN_TABLES`. `kind: "live"` scores the logged `window_open`/`window_close` events, `kind: "live_shadow"` the logged `window_shadow` events of the variant's `detector` (default `fusion`, `v3_alt` for the v3 shadow detector). A re-open of an already open room and a `startup` event close the earlier unclosed episode. Variants with `since` (live_shadow defaults to `shadow_since`) are scored only from that instant: episodes, absences and labels before it are not counted. Variant names must be unique.

Replay environment added for the benchmark: `HEATD_AIRWIN_FROM`, `HEATD_AIRWIN_TO` (UTC minutes), `HEATD_AIRWIN_EPISODES` (writes `room,from_ms,to_ms,source` and returns), `HEATD_AIRWIN_AWAY` (csv of away spans, the replay then sets the per-room away context), `HEATD_AIRWIN_FRESH` (csv of spans where the fusion `away_fresh` flag holds, default equal to away), `HEATD_AIRWIN_BUNDLE` (bundle folder). `HEATD_AIRWIN_SET` also takes the v3 keys `hold_min`, `rearm_min`, `room_z`, `setpoint_guard_min` (config) and `th_<channel>` (set), `ths_<channel>` (scale), `thmin_<channel>` (floor), `th_room_scale`, `house_clip`, `veto_pad_min` (bundle, applied to every nightly bundle).

## Episode variants and PINN detector

`{"name", "kind": "episodes", "path"}` scores a csv `room,from_ms,to_ms,source` written by any external detector with the same Scorer. `python -m heattrain winpinn <config.json>` (needs torch: `uv run --with torch ...`; the config is a winbench config with a `pinn` section merged over `PINN` in `windowpinn.py`, `work` must hold the winbench `dump/`, `labels.json` and `runs/away_*.csv`) fits a physics-residual room model per cross-fit fold (rooms coupled by wall and ceiling conductances, outdoor, valve heat, solar, a small network for the predictable unexplained flux, optional latent hallway temperature), turns the causal windowed ODE residual into a per-room z, calibrates the threshold on out-of-fold normal minutes and writes episode csvs plus veto filters on existing episode csvs.

## Labels

- Absence (hard negative): union of `watch_state` away runs (by event time) and `presence_leave` to `presence_arrive` spans, minus `phone_presence` present intervals (a phone in the WLAN means home, phone absence alone never means away), runs of at least 30 min. The negative interval starts 10 min after leaving. Every new open alarm that starts inside is false while the user is away.
- Away gates for the replay: `oracle` uses the absence runs without padding, known from the start. `signal_gate` approximates what heatd could have known from signals: `watch_state` away by receive time (queued uploads arrive late) plus leave spans starting after `guard_min`, minus phone-home. `heatd` models what production heatd actually knew: the logged `decisions` occupancy `away`, held until the next logged occupancy; `away_fresh` (used by fusion) additionally requires the logged `contact_age_min`, aged forward, to stay within `still_contact_timeout_min`. `labels.json` `gate_check` counts logged `window_suppressed` reason `away` events inside each gate. The production-faithful baseline is the gate whose replay best reproduces the logged detector (see replay fidelity), reported in `baseline.md`.
- Causal gates: `gates` maps a name to `{guard_min, phone_min, silent_min, hold_max_min, watch_min}`; a replay variant uses it as `away`. Minute by minute the gate is on after a `presence_leave` (event time is backdated to the start of the leave, so `guard_min` models the delay until heatd confirmed it) until a `presence_arrive`, and with `phone_min` also while the phone has been gone from the WLAN that long and no live (not queued) watch message arrived for `silent_min`; a phone known to be at home always switches it off. `hold_max_min` caps how long one piece of evidence holds, `watch_min` is a watch-silence-only what-if. Reports add a gate quality table: share of padded absence minutes covered, gate hours outside any absence (stale), gate minutes inside positive label spans.
- User answers: `labels` rows of source `window` with answer yes or no, voided answers dropped. The interval is the overlapping `window_episode`, else the answer time minus 10 min.
- Config statements (`today`, `confirmed`): rooms stated open are positives, rooms stated closed are negatives; a room without a thermostat is listed but not scored. Answers inside the stated span are not counted twice.

## Metrics

Per split (`all`, `train`, `holdout`; holdout = last `holdout_days` local days) and per local day:

- `false_in_absence`, `false_per_absence_hour`: episodes starting inside a padded absence, per absence hour (all rooms summed).
- `neg_hit` / `neg_total`: negative label spans overlapped by any episode of that room.
- `pos_hit` / `pos_total`: positive spans with an open state within [start - 2, start + 15] min (soft positives with unknown start: +20 min), `delay_median_min`, `pos_coverage` (fraction of positive minutes covered).
- `false_off_min`, `false_valve_min`: minutes the setpoint is forced to frost by false episodes (starting in absence or overlapping a negative), and the same weighted by the logged valve opening (heating demand lost).
- `opens`, `frost_min`: all episodes and their minutes, including unlabelled ones.

Fidelity: for a replay variant and its logged reference, episodes are matched per room by start within `match_min` (5 min); recall, precision, median start shift and minute Jaccard are reported.

## Limits

- Labels are sparse: unlabelled episodes are neither true nor false, so `opens` and `frost_min` are context, not accuracy.
- The replay is open loop (recorded valve and temperatures from the live control), see `docs/heatd.md`.
- Nightly bundles exist only for the days still kept; earlier days use the oldest available one.
- Tune on `train`, report `holdout`; positives in the holdout are few.

## Learned acceptance filter (winlearn)

`python -m heattrain.winlearn <config.json>` (config keys `bench`, `work`) builds per-room per-minute features from the benchmark dump (slopes, drop from rolling max, plan setpoint with frost-forced values masked, valve while heating allowed, neighbour slopes, house minimum slope, candidate age) and trains a logistic model on absence and negative-label minutes against positive-label minutes. Scores are leave-one-day-out on train days; holdout days use a model fitted on train days only. Candidate episodes come from a replay variant (`candidates`), the model accepts them and the hysteresis picks start and end. Setpoint values at or below `frost_max` are the controller's own frost reaction and are masked so the model cannot read the detector's output.
