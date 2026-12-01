"""Should season-end CAM use MPG instead of Min% only for players who missed games?

CAM (`cam_gbpm_v3_psos`) is `adj_gbpm_psos * mp_factor * gp_weight`, with
`mp_factor = (Min% / mean)^0.5` and `gp_weight = GP / (GP + 8)`. Min% is the
share of the team's SEASON minutes, so a player who misses games is penalised
twice: Min% falls because the team played on without him, and GP shrinks
harder. #414 measured a full switch to MPG (`min_factor`, already computed as
`min_adj_gbpm_v3_psos`) in October 2026: about 0.7% better year over year,
calibrated on injured players, but worse on team attribution (same-season R^2
0.951 vs 0.964), a tie on awards. Not shipped. That script was not kept; this
rebuilds its evaluations and adds the narrower lever #414 proposed: touch only
players who missed a large share of their team's games.

Every variant keeps the rate and the GP shrink and changes only the factor.
`avail = GP / team games` (team games = the most any player on the team's
Torvik rows played, so both sides count D1 games only).

    A        served: mp_factor
    B        min_factor (MPG) for everyone, the October switch
    C_t      min_factor when avail < t, else mp_factor
    D_t      mp_factor / sqrt(max(avail, t)): Min% with the missed-games part
             of its penalty undone for availability down to t, and capped
             there. Healthy players (avail = 1) are untouched; D_0 undoes it
             fully (Min% as if he had played every game), D_1 is A.

Evaluations, the ones #414 judged by:

    yoy      walk-forward (train < S, score S): next season's rate
             (`adj_gbpm_psos`, variant-neutral) from this season's CAM, linear,
             weighted by next-season minutes; plus next season's served CAM.
    injury   the same residuals on GP < 60% of team games and MPG >= 25.
    team     same-season R^2 of team AdjEM on the sum of its players' CAM;
             prior roster: next season's AdjEM on the sum of this season's CAM
             over the players who are on the team next season.
    awards   NDCG@25 per season against consensus All-Americans
             (`data/awards/consensus_all_americans.csv`, gain 3/2/1 by team,
             +1 for player of the year), names matched within the season.

Accept bar (#414, project memory): keep A's team attribution (no meaningful
loss) while fixing the injury slice; awards plus year-over-year decide.

Comparison script only; writes nothing to the database or the models.

Run:  cd training && ./.venv/bin/python experiments/experiment_cam_injury_minutes_factor.py
"""

from __future__ import annotations

import os as _os
import sys as _sys

_sys.path.insert(0, _os.path.dirname(_os.path.dirname(_os.path.abspath(__file__))))

import argparse
import datetime as dt
import json
import re
from pathlib import Path

import numpy as np
import pandas as pd
from sqlalchemy import text

from compute_cae import EVAL_DIR
from db import get_engine

FIRST_SEASON, LAST_SEASON = 2015, 2026
WALK_FROM = 2017
THRESHOLDS = [0.6, 0.7, 0.8]
D_FLOORS = [0.0, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
INJURY_AVAIL, INJURY_MPG = 0.6, 25.0
NEXT_MIN_GP = 10
AWARDS = Path(__file__).resolve().parents[2] / "data" / "awards" / "consensus_all_americans.csv"

QUERY = text(
    """
    SELECT t.season, t.torvik_pid AS pid, t.player_name, t.team_name, p.team_id,
           t.games_played::float8 AS gp, t.total_minutes::float8 AS mpg,
           t.adj_gbpm_psos::float8 AS rate, t.mp_factor::float8 AS mpf,
           t.min_factor::float8 AS mnf, t.gp_weight::float8 AS gpw,
           t.cam_gbpm_v3_psos::float8 AS cam,
           tss.adj_efficiency_margin::float8 AS team_adjem
      FROM torvik_player_stats t
      JOIN players p ON p.id = t.player_id
      LEFT JOIN team_season_stats tss ON tss.team_id = p.team_id AND tss.season = t.season
     WHERE t.season BETWEEN :lo AND :hi AND t.torvik_pid IS NOT NULL
       AND t.adj_gbpm_psos IS NOT NULL AND t.mp_factor IS NOT NULL
       AND t.min_factor IS NOT NULL AND t.gp_weight IS NOT NULL
       AND abs(t.cam_gbpm_v3_psos) <= 30
    """
)


def load(engine) -> pd.DataFrame:
    df = pd.read_sql(QUERY, engine, params={"lo": FIRST_SEASON, "hi": LAST_SEASON})
    # One row per player-season: his main team (most games) for a mid-season mover.
    df = df.sort_values("gp", ascending=False).drop_duplicates(["season", "pid"])
    team_games = df.groupby(["season", "team_name"]).gp.transform("max")
    df["avail"] = (df.gp / team_games).clip(upper=1.0)
    return df.reset_index(drop=True)


def variants(df: pd.DataFrame) -> dict[str, np.ndarray]:
    base = (df.rate * df.gpw).to_numpy()
    mpf, mnf, avail = df.mpf.to_numpy(), df.mnf.to_numpy(), df.avail.to_numpy()
    out = {"A": base * mpf, "B": base * mnf}
    for t in THRESHOLDS:
        out[f"C_{t}"] = base * np.where(avail < t, mnf, mpf)
    for f in D_FLOORS:
        out[f"D_{f}"] = base * mpf / np.sqrt(np.maximum(avail, max(f, 1e-6)))
    return out


def yoy(df: pd.DataFrame, v: dict[str, np.ndarray]) -> dict:
    nxt = df[["season", "pid", "rate", "cam", "gp", "mpg", "team_id"]].copy()
    nxt["season"] -= 1
    pairs = df.reset_index().merge(nxt, on=["season", "pid"], suffixes=("", "_n"))
    pairs = pairs[pairs.gp_n >= NEXT_MIN_GP]
    idx = pairs["index"].to_numpy()
    wts = (pairs.gp_n * pairs.mpg_n).to_numpy()
    injured = ((pairs.avail < INJURY_AVAIL) & (pairs.mpg >= INJURY_MPG)).to_numpy()
    tseason = pairs.season.to_numpy() + 1
    out = {"n": int(len(pairs)), "n_injury": int(injured.sum()), "variants": {}}
    for name, x_all in v.items():
        x = x_all[idx]
        res = {}
        for target in ("rate_n", "cam_n"):
            y = pairs[target].to_numpy()
            pred = np.full(len(y), np.nan)
            for s in range(WALK_FROM, LAST_SEASON + 1):
                tr, te = tseason < s, tseason == s
                if not te.any():
                    continue
                X = np.column_stack([np.ones(tr.sum()), x[tr]])
                w = np.sqrt(wts[tr])
                coef, *_ = np.linalg.lstsq(X * w[:, None], y[tr] * w, rcond=None)
                pred[te] = coef[0] + coef[1] * x[te]
            m = ~np.isnan(pred)
            err = np.abs(pred - y)
            seasons = {
                int(s): float(np.average(err[m & (tseason == s)], weights=wts[m & (tseason == s)]))
                for s in range(WALK_FROM, LAST_SEASON + 1)
                if (m & (tseason == s)).any()
            }
            inj = m & injured
            res[target] = {
                "wmae": float(np.average(err[m], weights=wts[m])),
                "by_season": seasons,
                "injury_bias": float((y[inj] - pred[inj]).mean()),
                "injury_mae": float(err[inj].mean()),
                "healthy_bias": float((y[m & ~injured] - pred[m & ~injured]).mean()),
            }
        out["variants"][name] = res
    return out


def team(df: pd.DataFrame, v: dict[str, np.ndarray]) -> dict:
    out = {}
    has = df.team_adjem.notna().to_numpy() & df.team_id.notna().to_numpy()
    nxt = df[["season", "pid", "team_id", "team_adjem"]].copy()
    nxt["season"] -= 1
    moved = df.reset_index().merge(nxt, on=["season", "pid"], suffixes=("", "_n"))
    moved = moved[moved.team_id_n.notna() & moved.team_adjem_n.notna()]
    for name, x in v.items():
        d = df[has].assign(x=x[has])
        g = d.groupby(["season", "team_id"]).agg(x=("x", "sum"), y=("team_adjem", "first"))
        same = float(np.corrcoef(g.x, g.y)[0, 1] ** 2)
        per_season = g.groupby(level=0).apply(lambda s: np.corrcoef(s.x, s.y)[0, 1] ** 2)
        m = moved.assign(x=x[moved["index"].to_numpy()])
        h = m.groupby(["season", "team_id_n"]).agg(x=("x", "sum"), y=("team_adjem_n", "first"))
        prior = float(np.corrcoef(h.x, h.y)[0, 1] ** 2)
        prior_season = h.groupby(level=0).apply(lambda s: np.corrcoef(s.x, s.y)[0, 1] ** 2)
        out[name] = {
            "same_r2": same,
            "same_r2_by_season": {int(k): float(val) for k, val in per_season.items()},
            "prior_r2": prior,
            "prior_r2_by_season": {int(k) + 1: float(val) for k, val in prior_season.items()},
        }
    return out


def norm(name: str) -> str:
    s = re.sub(r"[.'\-]", "", str(name).lower())
    return re.sub(r"\s+(jr|sr|ii|iii|iv|v)$", "", s).strip()


def awards(df: pd.DataFrame, v: dict[str, np.ndarray]) -> dict:
    aa = pd.read_csv(AWARDS)
    aa["key"] = aa.player.map(norm)
    aa["gain"] = (4 - aa.consensus_team).clip(lower=1) + aa.poy.astype(bool).astype(int)
    df = df.assign(key=df.player_name.map(norm))
    matched = aa.merge(df[["season", "key"]].drop_duplicates(), on=["season", "key"])
    out = {"listed": int(len(aa)), "matched": int(len(matched)), "variants": {}}
    gains = {(r.season, r.key): r.gain for r in aa.itertuples()}
    for name, x in v.items():
        d = df.assign(x=x)
        ndcgs = {}
        for s, sub in d.groupby("season"):
            ideal = sorted((g for (ss, _), g in gains.items() if ss == s), reverse=True)[:25]
            if not ideal:
                continue
            top = sub.nlargest(25, "x")
            # An award counts once: two players sharing a normalised name in
            # the top 25 would otherwise both collect it.
            seen, dcg = set(), 0.0
            for i, k in enumerate(top.key):
                if k not in seen:
                    dcg += gains.get((s, k), 0) / np.log2(i + 2)
                    seen.add(k)
            idcg = sum(g / np.log2(i + 2) for i, g in enumerate(ideal))
            ndcgs[int(s)] = dcg / idcg
        out["variants"][name] = {"ndcg25": float(np.mean(list(ndcgs.values()))), "by_season": ndcgs}
    return out


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", type=Path, default=None)
    args = ap.parse_args()

    df = load(get_engine())
    v = variants(df)
    injured = (df.avail < INJURY_AVAIL) & (df.mpg >= INJURY_MPG)
    print(f"{len(df):,} player-seasons {FIRST_SEASON}-{LAST_SEASON}; injury slice {injured.sum():,}")
    print(f"served A reproduces cam_gbpm_v3_psos: max |diff| {np.abs(v['A'] - df.cam).max():.2e}")

    y, t, a = yoy(df, v), team(df, v), awards(df, v)
    summary = {"rows": len(df), "yoy": y, "team": t, "awards": a}

    base_r = y["variants"]["A"]["rate_n"]
    base_c = y["variants"]["A"]["cam_n"]
    print(f"\nyoy pairs {y['n']:,} (injury {y['n_injury']}); awards matched {a['matched']}/{a['listed']}")
    hdr = (
        f"{'var':>7} {'rate wMAE':>10} {'d%':>6} {'s+':>4} {'inj bias':>9} {'inj MAE':>8}"
        f" {'cam wMAE':>9} {'d%':>6} {'s+':>4} {'same R2':>8} {'prior R2':>9} {'p s+':>5} {'NDCG25':>7} {'aw s+':>6}"
    )
    print(hdr)
    for name in v:
        r, c = y["variants"][name]["rate_n"], y["variants"][name]["cam_n"]
        tt, aw = t[name], a["variants"][name]
        s_r = sum(r["by_season"][s] < base_r["by_season"][s] for s in r["by_season"])
        s_c = sum(c["by_season"][s] < base_c["by_season"][s] for s in c["by_season"])
        s_p = sum(tt["prior_r2_by_season"][s] > t["A"]["prior_r2_by_season"][s] for s in tt["prior_r2_by_season"])
        s_a = sum(aw["by_season"][s] > a["variants"]["A"]["by_season"][s] for s in aw["by_season"])
        s_a_tie = sum(aw["by_season"][s] == a["variants"]["A"]["by_season"][s] for s in aw["by_season"])
        print(
            f"{name:>7} {r['wmae']:10.4f} {100 * (r['wmae'] / base_r['wmae'] - 1):+6.2f} {s_r:>4}"
            f" {r['injury_bias']:+9.2f} {r['injury_mae']:8.2f}"
            f" {c['wmae']:9.4f} {100 * (c['wmae'] / base_c['wmae'] - 1):+6.2f} {s_c:>4}"
            f" {tt['same_r2']:8.4f} {tt['prior_r2']:9.4f} {s_p:>5} {aw['ndcg25']:7.3f} {s_a:>3}/{s_a_tie}t"
        )

    out = args.out or (EVAL_DIR / f"cam_injury_minutes_factor_{dt.date.today():%Y%m%d}_summary.json")
    out.write_text(json.dumps(summary, indent=2, default=str) + "\n")
    print(f"\nwrote {out}")


if __name__ == "__main__":
    main()
