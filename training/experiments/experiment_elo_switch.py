"""Does switching the served game models to the in-house Elo hold up on the
served pipeline? (#522, the acceptance check for NatStat migration plan §4.5
step 6.)

#507 (`experiment_elo_source.py`) chose the in-house Elo on a Nov 20 frame with
one LightGBM fit per arm. This re-checks that verdict on the frame the switch
actually trains on, and measures what one fit per arm cannot: the game models'
own run-to-run spread. Every fit samples 70% of rows and features
(`feature_fraction` / `bagging_fraction`), so a comparison of two single fits
can move by about 0.01 margin MAE when an unrelated feature changes on 1% of
games, which is the size of the effect being judged.

Arms, on one pickled pit frame, identical except `diff_elo`:
  inhouse  `team_game_elo.elo_before` (what #522 serves and trains on)
  natstat  NatStat's pre-game Elo as the pre-#522 `features.py` assembled it:
           `game_forecasts` first, then the `team_elo_games` log, then its own
           incremental fallback (well under 1% of team-games)

Judge: `train_heldout_game_models.py`'s loop. Each season from the second
fitted on strictly earlier seasons with `train.fit_final_models`, scored on its
own season. Repeated per seed; the seed is set on every LightGBM model
`train.py` builds, by swapping `lgb.LGBMRegressor` / `LGBMClassifier` for
subclasses that pass `random_state`, so `train.py` is untouched. `default`
leaves LightGBM's own seeds, which is how the served models are fitted.

Usage (the frame is the pickle + .json column lists the pit retrain wrote):

  cd training && DATABASE_URL=... ./.venv/bin/python experiments/experiment_elo_switch.py \\
      --frame frames/game_pit_522.pkl --seeds default,1,2,3,4,5 --out /tmp/elo_switch.json
"""

from __future__ import annotations

import os as _os
import sys as _sys

_sys.path.insert(0, _os.path.join(_os.path.dirname(_os.path.abspath(__file__)), ".."))
_sys.path.insert(0, _os.path.dirname(_os.path.abspath(__file__)))

import argparse
import contextlib
import io
import json
import math
import time

import numpy as np
import pandas as pd

WINDOWS = {"2016-2026": 2016, "2021-2026": 2021}
LAST_SEASON = 2026
# The pre-#522 incremental fallback (`features.compute_elo_series`), kept here
# because #522 removed it from features.py.
FALLBACK_K, FALLBACK_HOME, FALLBACK_INIT = 20.0, 3.5, 1500.0


def natstat_elo(engine, seasons: list[int]) -> dict:
    """{(team_id, game_id): pre-game Elo} as the pre-#522 frame built it."""
    games = pd.read_sql(
        """SELECT g.id AS game_id, g.game_date, g.is_neutral_site,
                  g.home_team_id, g.away_team_id, g.home_score, g.away_score
             FROM games g
            WHERE g.season = ANY(%(s)s) AND g.home_score IS NOT NULL AND g.away_score IS NOT NULL
              AND g.home_team_id IS NOT NULL AND g.away_team_id IS NOT NULL
            ORDER BY g.game_date, g.id""",
        engine, params={"s": seasons})
    rating, fallback = {}, {}
    for r in games.itertuples(index=False):
        h, a = rating.get(r.home_team_id, FALLBACK_INIT), rating.get(r.away_team_id, FALLBACK_INIT)
        fallback[(r.home_team_id, r.game_id)], fallback[(r.away_team_id, r.game_id)] = h, a
        ha = 0.0 if r.is_neutral_site else FALLBACK_HOME
        exp = 1.0 / (1.0 + 10.0 ** ((a - h - ha) / 400.0))
        m = r.home_score - r.away_score
        act = 1.0 if m > 0 else (0.0 if m < 0 else 0.5)
        delta = FALLBACK_K * np.log(abs(m) + 1) * (2.2 / ((h - a) * 0.001 + 2.2)) * (act - exp)
        rating[r.home_team_id], rating[r.away_team_id] = h + delta, a - delta

    # The forecast row's own home/away team ids, as the pre-#522 loader read
    # them: on a game the swap repair later relabelled they keep the feed's
    # orientation, and the baseline is what was served, so it keeps it too.
    ns = {}
    fc = pd.read_sql(
        """SELECT gf.game_id, gf.home_team_id, gf.away_team_id, gf.home_elo_before, gf.away_elo_before
             FROM game_forecasts gf
            WHERE gf.season = ANY(%(s)s) AND gf.home_elo_before IS NOT NULL""",
        engine, params={"s": seasons})
    for r in fc.itertuples(index=False):
        ns[(r.home_team_id, r.game_id)] = r.home_elo_before
        ns[(r.away_team_id, r.game_id)] = r.away_elo_before
    log = pd.read_sql(
        """SELECT g.id AS game_id, t.id AS team_id, e.elo_after - e.elo_change AS elo_before
             FROM team_elo_games e
             JOIN games g ON g.natstat_id = e.game_code
             JOIN teams t ON t.natstat_id = e.team_code AND t.season = g.season
            WHERE g.season = ANY(%(s)s) AND t.id IN (g.home_team_id, g.away_team_id)""",
        engine, params={"s": seasons})
    for r in log.itertuples(index=False):
        ns.setdefault((r.team_id, r.game_id), r.elo_before)
    out = {k: ns.get(k, v) for k, v in fallback.items()}
    for k, v in ns.items():
        out.setdefault(k, v)
    return out


def inhouse_elo(engine) -> dict:
    ih = pd.read_sql("SELECT game_id::text AS g, team_id::text AS t, elo_before FROM team_game_elo", engine)
    return {(t, g): e for g, t, e in ih.itertuples(index=False)}


def seeded_lightgbm(seed_box: dict) -> None:
    """Make every LGBMRegressor / LGBMClassifier train.py builds take seed_box['value']."""
    import lightgbm as lgb

    reg, clf = lgb.LGBMRegressor, lgb.LGBMClassifier

    class SeededReg(reg):
        def __init__(self, **kw):
            kw.setdefault("random_state", seed_box["value"])
            super().__init__(**kw)

    class SeededClf(clf):
        def __init__(self, **kw):
            kw.setdefault("random_state", seed_box["value"])
            super().__init__(**kw)

    lgb.LGBMRegressor, lgb.LGBMClassifier = SeededReg, SeededClf


def walk_forward(d: pd.DataFrame, cols: list[str], total_cols: list[str]) -> pd.DataFrame:
    from train import fit_final_models

    seasons = sorted(int(s) for s in d["season"].unique())
    parts = []
    for season in seasons[1:]:
        train = d[d["season"] < season].reset_index(drop=True)
        test = d[d["season"] == season].reset_index(drop=True)
        with contextlib.redirect_stdout(io.StringIO()):
            fit = fit_final_models(train, cols, total_cols)
        y = test["margin"].to_numpy()
        pw = np.clip(fit["win"].predict_proba(test[cols])[:, 1], 1e-6, 1 - 1e-6)
        hw = (y > 0).astype(float)
        parts.append(pd.DataFrame({
            "season": season,
            "margin_mae": np.abs(fit["margin"].predict(test[cols]) - y),
            "total_mae": np.abs(fit["total"].predict(test[total_cols]) - test["total"].to_numpy()),
            "win_logloss": -(hw * np.log(pw) + (1 - hw) * np.log(1 - pw)),
        }))
    return pd.concat(parts, ignore_index=True)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--frame", required=True, help="pit frame pickle (+ .json [feature_cols, sum_cols])")
    ap.add_argument("--seeds", default="default,1,2,3,4,5")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    seed_box = {"value": None}
    seeded_lightgbm(seed_box)  # before train.py is imported anywhere

    from db import get_engine
    from features import completeness_subset

    df = pd.read_pickle(args.frame)
    cols, sums = json.load(open(args.frame + ".json"))
    total_cols = cols + sums
    df = df.dropna(subset=completeness_subset(total_cols))
    df = df[df["season"] <= LAST_SEASON].reset_index(drop=True)

    engine = get_engine()
    seasons = sorted(int(s) for s in df["season"].unique())
    ns = natstat_elo(engine, seasons)
    ih = inhouse_elo(engine)
    h_ns = np.array([ns.get(k, FALLBACK_INIT) for k in zip(df["home_team_id"], df["game_id"])], dtype=float)
    a_ns = np.array([ns.get(k, FALLBACK_INIT) for k in zip(df["away_team_id"], df["game_id"])], dtype=float)
    h_ih = np.array([ih[(str(t), str(g))] for t, g in zip(df["home_team_id"], df["game_id"])])
    a_ih = np.array([ih[(str(t), str(g))] for t, g in zip(df["away_team_id"], df["game_id"])])
    arms = {"inhouse": df.assign(diff_elo=h_ih - a_ih), "natstat": df.assign(diff_elo=h_ns - a_ns)}

    runs = []
    for seed in args.seeds.split(","):
        seed_box["value"] = None if seed == "default" else int(seed)
        per_game = {}
        for arm, d in arms.items():
            t0 = time.time()
            per_game[arm] = walk_forward(d, cols, total_cols)
            print(f"seed {seed} {arm:8} margin MAE {per_game[arm]['margin_mae'].mean():.4f} "
                  f"({time.time() - t0:.0f}s)", flush=True)
        A, B = per_game["inhouse"], per_game["natstat"]
        run = {"seed": seed, "windows": {}}
        for w, start in WINDOWS.items():
            k = A["season"] >= start
            run["windows"][w] = {}
            for m in ("margin_mae", "total_mae", "win_logloss"):
                d = (A[m] - B[m])[k]
                run["windows"][w][m] = {
                    "inhouse": float(A.loc[k, m].mean()), "natstat": float(B.loc[k, m].mean()),
                    "diff": float(d.mean()),
                    "paired_z": float(d.mean() / (d.std(ddof=1) / math.sqrt(len(d)))),
                    "seasons_inhouse_better": int(sum(
                        A.loc[(A.season == s), m].mean() < B.loc[(B.season == s), m].mean()
                        for s in sorted(A.loc[k, "season"].unique()))),
                    "n_seasons": int(A.loc[k, "season"].nunique()), "n_games": int(k.sum()),
                }
        runs.append(run)
        json.dump({"frame": args.frame, "runs": runs}, open(args.out, "w"), indent=1)

    summary = {}
    for w in WINDOWS:
        summary[w] = {}
        for m in ("margin_mae", "total_mae", "win_logloss"):
            d = np.array([r["windows"][w][m]["diff"] for r in runs])
            summary[w][m] = {"diff_mean": float(d.mean()),
                             "diff_sd_across_seeds": float(d.std(ddof=1)) if len(d) > 1 else None,
                             "seeds_inhouse_worse": int((d > 0).sum()), "n_seeds": len(d)}
    json.dump({"frame": args.frame, "runs": runs, "summary": summary}, open(args.out, "w"), indent=1)
    print(json.dumps(summary, indent=1))


if __name__ == "__main__":
    main()
