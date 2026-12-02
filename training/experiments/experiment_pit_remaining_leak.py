"""Does what the point-in-time path still reads whole-season move a projection (#274)?

`experiment_pit_feature_leak.py` found the leak in end-of-season team strength,
and Elo, adjusted efficiency, SOS and tempo are now point-in-time on the
serving path (`pit_team`). Four families are still read whole-season for a past
cutoff: four factors, record, the non-CamPom roster aggregates and rolling
form. That script swapped them one at a time, pooled over whole seasons, and
found nothing. This asks the two questions it did not:

  - all four together, which is what serving actually feeds the model;
  - by month: November-December, where a team's whole-season four factors and
    record are furthest from its first few games, against January on.

Same method: a margin model with the served hyperparameters, trained on
seasons before the target from the fully pre-game frame, scores the target
season with every feature pre-game ("honest") and with the still-leaked
families replaced by each team's end-of-season value. The model never changes
between the two, so any movement comes from the inputs. Three seeds.

Reported per season and window: MAE, ATS against the line, the paired ATS
difference (games where the two disagree on the side, and how those went), and
how far the swap moves the projection.

Lines: the per-game file `backtest-picks --out` writes (`home_spread`, ESPN
first), so every season is graded on one source; its line MAE is printed.

`--target total` asks the same of the totals model: its 49 diffs plus the 9
level sums, the sums of the swapped families rebuilt from the same end-of-season
values, graded on MAE, bias and over/under against the total line. Totals have
a reason to differ: a team's end-of-season shooting and scoring carry the
season's actual scoring level, which a margin barely depends on.

Run:  cd training && ./.venv/bin/python experiments/experiment_pit_remaining_leak.py \\
          --frame frame.pkl --picks picks.csv --seasons 2022,2023,2024,2025,2026 \\
          [--target total] --out eval_history/pit_remaining_leak_YYYYMMDD_summary.json

The frame is the pickled `build_feature_matrix` output under
GBPM_VARIANT=pit_cam_v3 (a dict with `df`, or the frame itself).
Comparison script only; writes nothing to the database or the models.
"""

from __future__ import annotations

import os as _os
import sys as _sys

_HERE = _os.path.dirname(_os.path.abspath(__file__))
_sys.path.insert(0, _os.path.dirname(_HERE))
_sys.path.insert(0, _HERE)

import argparse
import json
import math

import numpy as np
import pandas as pd

import experiment_pit_feature_leak as leak
from features import completeness_subset

SEEDS = (1, 2, 3)

# What `features.rs::build_all_features_pit` still reads whole-season.
# `adj_tempo` is point-in-time now (`pit_team`), so it is not in four factors.
STILL_LEAKED_PARTS = {
    "record": ("win_pct", "point_diff", "pythag_win_pct", "road_win_pct"),
    "four factors": (
        "effective_fg_pct", "turnover_pct", "off_rebound_pct", "ft_rate",
        "opp_effective_fg_pct", "opp_turnover_pct", "def_rebound_pct", "opp_ft_rate",
    ),
    "roster": tuple(leak.ROSTER),
    "form": tuple(leak.FORM),
}
ALL_GROUPS = {**leak.TEAM, **leak.ROSTER, **leak.FORM}
# The totals model's level sums: sum name -> the home_/away_ column behind it,
# from `build_feature_matrix`'s `sum_pairs`. Only these are rebuilt by a swap;
# tempo and the adjusted ratings are already point-in-time.
SUMS = {
    "effective_fg_pct": "cum_efg_pct",
    "opp_effective_fg_pct": "cum_opp_efg_pct",
    "w_ppg": "w_ppg",
    "w_ortg": "w_ortg",
    "off_rebound_pct": "cum_orb_pct",
    "def_rebound_pct": "cum_def_reb_pct",
}
WINDOWS = {
    "all": lambda d: np.ones(len(d), bool),
    "nov_dec": lambda d: d["game_date"].dt.month.isin([11, 12]).to_numpy(),
    "jan_on": lambda d: ~d["game_date"].dt.month.isin([11, 12]).to_numpy(),
}


def load_frame(path: str) -> tuple[pd.DataFrame, list[str]]:
    obj = pd.read_pickle(path)
    df = obj["df"] if isinstance(obj, dict) else obj
    cols = ["venue", "is_conference_game", "diff_win_pct"] + [
        c for c in df.columns if c.startswith("diff_") and c != "diff_win_pct"
    ]
    leak.check_mapping(df, cols)
    df = df.copy()
    df["game_date"] = pd.to_datetime(df["game_date"])
    df["game_id"] = df["game_id"].astype(str)
    return df, cols


def swap_with_sums(test, end, names):
    """`leak.swap`, plus the level sums of any swapped column."""
    out = leak.swap(test, end, names)
    swapped_cols = set(names.values())
    for name, col in SUMS.items():
        if col in swapped_cols:
            out[f"sum_{name}"] = test["home_team_id"].map(end[col]) + test["away_team_id"].map(end[col])
    return out


def fit_target(train, cols, seed, target):
    """`leak.fit` for any target: tree count picked on the last training season."""
    import lightgbm as lgb

    last = train["season"].max()
    early, late = train[train["season"] < last], train[train["season"] == last]
    params = dict(leak.PARAMS, seed=seed, bagging_seed=seed, feature_fraction_seed=seed)
    trees = 300
    if not early.empty:
        probe = lgb.LGBMRegressor(n_estimators=leak.MAX_TREES, **params)
        probe.fit(early[cols], early[target], eval_set=[(late[cols], late[target])],
                  callbacks=[lgb.early_stopping(leak.EARLY_STOP, verbose=False)])
        trees = probe.best_iteration_
    model = lgb.LGBMRegressor(n_estimators=trees, **params)
    model.fit(train[cols], train[target])
    return model


def score_total(pred, base, total, line, mask):
    p, b, t, l = pred[mask], base[mask], total[mask], line[mask]
    has = ~np.isnan(l)
    pick = np.sign(p[has] - l[has])
    res = np.sign(t[has] - l[has])
    live = (pick != 0) & (res != 0)
    rate = float((pick[live] == res[live]).mean()) if live.any() else float("nan")
    return {
        "games": int(mask.sum()),
        "mae": float(np.abs(p - t).mean()),
        "bias": float((p - t).mean()),
        "ou": rate,
        "bets": int(live.sum()),
        "mean_abs_shift": float(np.abs(p - b).mean()),
    }


def picks_against(pred, margin, spread):
    """+1 a covered bet, -1 a lost one, 0 a push or no line, per game."""
    has = ~np.isnan(spread)
    out = np.zeros(len(pred))
    pick = np.sign(pred + np.nan_to_num(spread))
    result = np.sign(margin + np.nan_to_num(spread))
    live = has & (pick != 0) & (result != 0)
    out[live] = np.where(pick[live] == result[live], 1.0, -1.0)
    return out


def score(pred, base, margin, spread, mask):
    p, b, m, s = pred[mask], base[mask], margin[mask], spread[mask]
    has = ~np.isnan(s)
    res = picks_against(p, m, s)
    base_res = picks_against(b, m, s)
    bets = int((res != 0).sum())
    wins = int((res > 0).sum())
    differ = has & (np.sign(p + np.nan_to_num(s)) != np.sign(b + np.nan_to_num(s)))
    rate = wins / bets if bets else float("nan")
    return {
        "games": int(mask.sum()),
        "mae": float(np.abs(p - m).mean()),
        "ats": rate,
        "ats_se": math.sqrt(rate * (1 - rate) / bets) if bets else float("nan"),
        "bets": bets,
        # Paired: only games where the swap changes the side can move ATS.
        "sides_changed": int(differ.sum()),
        "changed_net_vs_honest": float(res[differ].sum() - base_res[differ].sum()) / 2,
        "mean_abs_shift": float(np.abs(p - b).mean()),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--frame", required=True)
    ap.add_argument("--picks", required=True, help="backtest-picks --out CSV (for the lines)")
    ap.add_argument("--seasons", default="2022,2023,2024,2025,2026")
    ap.add_argument("--target", choices=["margin", "total"], default="margin")
    ap.add_argument("--out")
    args = ap.parse_args()

    raw, cols = load_frame(args.frame)
    if args.target == "total":
        obj = pd.read_pickle(args.frame)
        cols = cols + list(obj["sum_cols"] if isinstance(obj, dict) else [c for c in raw.columns if c.startswith("sum_")])
    line_col = "home_spread" if args.target == "margin" else "total_line"
    lines = pd.read_csv(args.picks, usecols=["game_id", line_col])
    lines = lines.set_index(lines["game_id"].astype(str))[line_col]
    seasons = [int(s) for s in args.seasons.split(",")]

    variants = {"honest": {}}
    for label, names in STILL_LEAKED_PARTS.items():
        variants[f"{label} leaked"] = {n: ALL_GROUPS[n] for n in names}
    variants["all still-served leaked"] = {
        n: ALL_GROUPS[n] for names in STILL_LEAKED_PARTS.values() for n in names
    }

    complete = raw.dropna(subset=completeness_subset(cols)).reset_index(drop=True)
    report = {}
    for season in seasons:
        # End-of-season values from every game, before the completeness filter
        # drops a team's early rows (as in experiment_pit_feature_leak.py).
        end = leak.end_of_season(raw[raw["season"] == season], list(ALL_GROUPS.values()))
        train = complete[complete["season"] < season]
        test = complete[complete["season"] == season].reset_index(drop=True)
        margin = test["margin"].to_numpy(float)
        spread = test["game_id"].map(lines).to_numpy(float)
        has = ~np.isnan(spread)
        if args.target == "total":
            total = test["total"].to_numpy(float)
            line_mae = float(np.abs(spread[has] - total[has]).mean())
        else:
            line_mae = float(np.abs(spread[has] + margin[has]).mean())
        frames = {label: swap_with_sums(test, end, names) for label, names in variants.items()}
        preds = {label: [] for label in variants}
        for seed in SEEDS:
            model = fit_target(train, cols, seed, args.target)
            for label, frame in frames.items():
                preds[label].append(model.predict(frame[cols]))
        preds = {k: np.mean(v, axis=0) for k, v in preds.items()}
        base = preds["honest"]
        report[season] = {"line_mae": line_mae, "lined": int(has.sum()), "variants": {}}
        for label, pred in preds.items():
            report[season]["variants"][label] = {
                w: (score_total(pred, base, total, spread, f(test)) if args.target == "total"
                    else score(pred, base, margin, spread, f(test)))
                for w, f in WINDOWS.items()
            }
        print(f"\n{season}: {len(test)} games, {int(has.sum())} lined, line MAE {line_mae:.2f}", flush=True)
        if args.target == "total":
            for label, by_w in report[season]["variants"].items():
                print(f"  {label:26s} " + " | ".join(
                    f"{w} MAE {r['mae']:.3f} bias {r['bias']:+.2f} O/U {100 * r['ou']:.1f}%"
                    for w, r in by_w.items()), flush=True)
            continue
        for label, by_w in report[season]["variants"].items():
            cells = [
                f"{w} MAE {r['mae']:.3f} ATS {100 * r['ats']:.1f}% shift {r['mean_abs_shift']:.2f}"
                f" net {r['changed_net_vs_honest']:+.1f}/{r['sides_changed']}"
                for w, r in by_w.items()
            ]
            print(f"  {label:26s} " + " | ".join(cells), flush=True)

    if args.target == "total":
        pooled = {}
        for label in variants:
            pooled[label] = {}
            for w in WINDOWS:
                rows = [report[s]["variants"][label][w] for s in seasons]
                base_rows = [report[s]["variants"]["honest"][w] for s in seasons]
                games = sum(r["games"] for r in rows)
                pooled[label][w] = {
                    "mae": sum(r["mae"] * r["games"] for r in rows) / games,
                    "mae_delta_vs_honest": sum((r["mae"] - b["mae"]) * r["games"] for r, b in zip(rows, base_rows)) / games,
                    "bias": sum(r["bias"] * r["games"] for r in rows) / games,
                    "seasons_worse_than_honest": sum(r["mae"] > b["mae"] for r, b in zip(rows, base_rows)),
                }
        print("\npooled")
        for label, by_w in pooled.items():
            print(f"  {label:26s} " + " | ".join(
                f"{w} dMAE {r['mae_delta_vs_honest']:+.3f} bias {r['bias']:+.2f} worse {r['seasons_worse_than_honest']}/{len(seasons)}"
                for w, r in by_w.items()))
        if args.out:
            with open(args.out, "w") as f:
                json.dump({"target": "total", "seasons": seasons, "seeds": list(SEEDS),
                           "by_season": report, "pooled": pooled}, f, indent=2)
        return

    pooled = {}
    for label in variants:
        pooled[label] = {}
        for w in WINDOWS:
            rows = [report[s]["variants"][label][w] for s in seasons]
            base_rows = [report[s]["variants"]["honest"][w] for s in seasons]
            bets = sum(r["bets"] for r in rows)
            wins = sum(round(r["ats"] * r["bets"]) for r in rows)
            games = sum(r["games"] for r in rows)
            pooled[label][w] = {
                "ats": wins / bets,
                "bets": bets,
                "mae": sum(r["mae"] * r["games"] for r in rows) / games,
                "mae_delta_vs_honest": sum((r["mae"] - b["mae"]) * r["games"] for r, b in zip(rows, base_rows)) / games,
                "changed_net_vs_honest": sum(r["changed_net_vs_honest"] for r in rows),
                "sides_changed": sum(r["sides_changed"] for r in rows),
            }
    print("\npooled")
    for label, by_w in pooled.items():
        cells = [
            f"{w} ATS {100 * r['ats']:.1f}% dMAE {r['mae_delta_vs_honest']:+.3f}"
            f" net {r['changed_net_vs_honest']:+.1f}/{r['sides_changed']}"
            for w, r in by_w.items()
        ]
        print(f"  {label:26s} " + " | ".join(cells))

    if args.out:
        with open(args.out, "w") as f:
            json.dump({"seasons": seasons, "seeds": list(SEEDS), "by_season": report, "pooled": pooled}, f, indent=2)


if __name__ == "__main__":
    main()
