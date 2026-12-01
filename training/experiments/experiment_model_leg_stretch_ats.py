"""Does the free per-bucket blend from `experiment_model_leg_stretch.py` bet better (#515)?

#515's third acceptance criterion: a recalibrated early-season blend must be no
worse against frozen lines than the served one. This joins the held-out leg
dump to the per-game pick file, rebuilds the served and free blends walk-forward
with the stretch experiment's own `fit` / `predict` (fit on seasons < S, score
S), and grades every arm with the served pick rules from
`experiment_pick_selection.py`:

- spread: `served_spread_rule` (edge of 1 point, 2 in November-December);
- moneyline: the served edge of 0.02 over the vigged price, nothing past +500,
  and the same with #520's November-December handicap (0.06), which this also
  scores on past seasons, since `backtest-picks` cannot (#520 is dated).

A blend's win probability is its margin through `margin_to_win_prob` at the
point-in-time sigma, as `projection::blend_margins` serves it.

Three arms: `stored` (the file's own projection), `served` (the served blend
rebuilt from the legs, which must match `stored`; the join check prints how
closely) and `free`.

Inputs, both against the same database:

    cargo run --release --bin cstat-ingest -- measure-blend-accuracy --heldout --dump legs.csv
    cargo run --release --bin cstat-ingest -- backtest-picks \\
        --years 2016,2017,2018,2019,2020,2021,2022,2023,2024,2025,2026 --out picks.csv
    cd training && ./.venv/bin/python experiments/experiment_model_leg_stretch_ats.py \\
        --legs legs.csv --picks picks.csv --out eval_history/model_leg_stretch_ats_YYYYMMDD_summary.json

The pick file grades stored `game_projections`, which are honest for a past
season only when written by the held-out bundles (#468); the join check is
what confirms the legs and the stored rows came from the same models.

Reads the files only; writes nothing to the database or the models.
"""

from __future__ import annotations

import os as _os
import sys as _sys

_HERE = _os.path.dirname(_os.path.abspath(__file__))
_sys.path.insert(0, _os.path.dirname(_HERE))
_sys.path.insert(0, _HERE)

import argparse
import json

import numpy as np
import pandas as pd

import experiment_model_leg_stretch as stretch
import experiment_pick_selection as picks_lib

# `cstat_core::projection::PREDICT_SIGMA_PIT`, the sigma the blend's win
# probability is served at.
SIGMA_PIT = 11.03
# #520's November-December moneyline bar: MONEYLINE_MIN_EDGE + MONEYLINE_EARLY_HANDICAP.
MONEYLINE_EARLY_EDGE_520 = 0.06
LAST_SEASON = 2026


def win_prob(margin):
    """`projection::margin_to_win_prob` (logistic, 1.6 gaussian-matching scale)."""
    return 1.0 / (1.0 + np.exp(-1.6 * margin / SIGMA_PIT))


def rebuild(legs: pd.DataFrame) -> pd.DataFrame:
    legs = stretch.prepare(legs[legs.season <= LAST_SEASON].reset_index(drop=True))
    scored = [
        stretch.predict(legs[legs.season == s], stretch.fit(legs[legs.season < s]))
        for s in sorted(legs.season.unique())[2:]
    ]
    out = pd.concat(scored, ignore_index=True)[["game_id", "served", "free"]]
    out["game_id"] = out["game_id"].astype(str)
    return out


def grade(frame: pd.DataFrame, margin_col: str) -> dict[str, pd.Series]:
    d = frame.copy()
    d["projected_margin"] = d[margin_col]
    d["home_win_prob"] = win_prob(d[margin_col])
    market = picks_lib.spread_market(d)
    side, price = picks_lib.served_spread_rule(market)
    units = {"spread": picks_lib.settle(side, market.result, price)}
    for label, early_edge in (("moneyline", picks_lib.MONEYLINE_MIN_EDGE), ("moneyline_520", MONEYLINE_EARLY_EDGE_520)):
        parts = []
        for early, sub in d.groupby("early"):
            edge = early_edge if early else picks_lib.MONEYLINE_MIN_EDGE
            parts.append(picks_lib.moneyline_bets(sub, edge, picks_lib.LONGEST_MONEYLINE, None)[1])
        units[label] = pd.concat(parts)
    return units


def fmt(s: dict) -> str:
    if not s.get("bets"):
        return "-"
    return "%5d bets %5.1f%% %+8.1fu roi %+.3f z %+.1f" % (
        s["bets"], 100 * (s["win_pct"] or 0), s["units"], s["roi"], s["z"] or 0)


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--legs", required=True, help="measure-blend-accuracy --heldout --dump CSV (with game_id)")
    ap.add_argument("--picks", required=True, help="backtest-picks --out CSV")
    ap.add_argument("--out", help="write the summary JSON here")
    args = ap.parse_args()

    scored = rebuild(pd.read_csv(args.legs))
    pick_file = picks_lib.load(args.picks)
    pick_file["game_id"] = pick_file["game_id"].astype(str)
    df = pick_file.merge(scored, on="game_id", how="inner")

    gap = (df.served - df.projected_margin).abs()
    join = {
        "games": len(df),
        "served_vs_stored_max_abs": float(gap.max()),
        "served_vs_stored_share_within_0.1": float((gap <= 0.1).mean()),
    }
    print(json.dumps(join, indent=1))

    arms = {"stored": "projected_margin", "served": "served", "free": "free"}
    report: dict = {}
    for arm, col in arms.items():
        report[arm] = {}
        for market, units in grade(df, col).items():
            early = df.loc[units.index, "early"]
            report[arm][market] = {
                "all": picks_lib.summarize(units),
                "nov_dec": picks_lib.summarize(units[early]),
                "jan_on": picks_lib.summarize(units[~early]),
                "units_by_season": {
                    int(k): round(float(v), 1)
                    for k, v in units.groupby(df.loc[units.index, "season"]).sum().items()
                },
            }

    for market in ("spread", "moneyline", "moneyline_520"):
        print(f"\n== {market}")
        for window in ("all", "nov_dec", "jan_on"):
            for arm in arms:
                print(f"  {window:<7} {arm:<7} {fmt(report[arm][market][window])}")
        for arm in ("served", "free"):
            print(f"  units by season, {arm}: {report[arm][market]['units_by_season']}")

    if args.out:
        with open(args.out, "w") as f:
            json.dump({"join": join, "report": report}, f, indent=2)


if __name__ == "__main__":
    main()
