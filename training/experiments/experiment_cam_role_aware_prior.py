"""Should CAM's preseason prior learn a player's role faster than his rate?

The CAM shown in season (`compute_cam_rating`) blends the projection with the
stat on one games-played curve (K = 30 for returners, 20 for freshmen). The
projection is a full-season CAM, so it carries an assumed role: CAM multiplies
the per-possession rate by `(Min% / mean)^0.5`. A top freshman projected at 12
is projected as a starter. If he plays ten minutes a night, the stat says so
within a game or two, but the blend keeps most of the projection, role and all,
for weeks. Spot check that motivated this (2026-12-01): freshmen projected at
4+ who played under 15 MPG in their first five games finished 3.6 CAM below
projection on average; those at 28+ MPG finished 1.7 above.

This splits the prior into rate and role:

    mpf_hat     the minutes factor the projection implies, learned per fold from
                training seasons as E[remaining-games minutes factor | prior, kind]
    mpf_obs     the player's minutes factor over his games so far
    role        v * mpf_hat + (1 - v) * mpf_obs,  v = taper(K_role, GP)
    prior'      prior * (role / mpf_hat) ** ALPHA
    shown       w * prior' + (1 - w) * observed,  w = taper(K, GP)

K_role = inf leaves the prior as served, so the baseline is nested. K and K_role
are fitted jointly per kind (freshman / returner) on training-season MAE.

Candidates:
    served      K fixed at the served 30 / 20, no role term
    fitted      K fitted per kind, no role term (what a refit alone buys)
    role        K and K_role fitted per kind, ALPHA = 1
    role_half   the same with ALPHA = 0.5
    served_role_hist  served_role, with a returner's implied role also reading his
                own last-season minutes (least squares on prior bin + last mpf)
    served_role_closed  what compute_cam_rating serves: served_role_hist with the
                implied role in closed form (fit_closed_hat) and last season's
                factor read as MPG (--last-factor min_factor)
    served_role K fixed at the served 30 / 20, K_role fitted per kind: the
                shippable variant, which keeps the chosen responsiveness and adds
                only the role term

Replay, target and walk-forward as `experiment_cam_prior_group_k.py` (SOS term on
both sides, train < S, score S, S = 2021..2026), with one change: the parent
drops a player under 25% of minutes after the checkpoint, which removes exactly
the bench players this is about. Here the floor is MIN_REST_MIN_PCT (default 0;
`--min-rest-pct 25` reproduces the parent cohort). A player still needs
MIN_REST remaining games to be scored.

Comparison script only; writes nothing to the database or the models.

Run:  cd training && ./.venv/bin/python experiments/experiment_cam_role_aware_prior.py
"""

from __future__ import annotations

import os as _os
import sys as _sys

_here = _os.path.dirname(_os.path.abspath(__file__))
_sys.path.insert(0, _os.path.dirname(_here))
_sys.path.insert(0, _here)

import argparse
import datetime as dt
import json
from pathlib import Path

import numpy as np
import pandas as pd
from sqlalchemy import text

import experiment_cam_preseason_prior as parent
import experiment_cam_prior_group_k as gk
from compute_cae import EVAL_DIR
from db import get_engine
from walk_forward import WALK_FROM, folds

K_GRID = [10, 15, 20, 30, 40, 60, 80, 100, 120, 160]
K_ROLE_GRID = [0.5, 1, 2, 3, 5, 8, 12, 20, 40, np.inf]
SERVED_K = {"returner": 30.0, "freshman": 20.0}
N_BINS = 20

_orig_composite = parent.composite

# Last season's minutes factor, keyed to the season it is a prior for.
LAST_QUERY_SQL = (
    """
    SELECT DISTINCT ON (season, torvik_pid)
           season + 1 AS season, torvik_pid AS pid, {col}::float8 AS last_mpf
      FROM torvik_player_stats
     WHERE season BETWEEN :lo - 1 AND :hi - 1 AND torvik_pid IS NOT NULL
       AND {col} IS NOT NULL
     ORDER BY season, torvik_pid, total_minutes DESC NULLS LAST
    """
)
LAST_COL = "min_factor"


def composite_with_mpf(rows: pd.DataFrame, mean_min_pct: float) -> pd.DataFrame:
    g = _orig_composite(rows, mean_min_pct)
    g["mpf"] = (g.min_pct.clip(lower=0) / mean_min_pct) ** parent.MINUTES_EXPONENT
    return g


def load(engine, min_rest_pct: float) -> pd.DataFrame:
    parent.composite = composite_with_mpf
    parent.MIN_REST_MIN_PCT = min_rest_pct
    parent.PRIOR_QUERY = gk.PRIOR_QUERY
    parts = [parent.season_frame(engine, s)[0] for s in range(parent.FIRST_SEASON, parent.LAST_SEASON + 1)]
    df = pd.concat(parts, ignore_index=True)
    term = pd.read_sql(gk.SOS_QUERY, engine, params={"lo": parent.FIRST_SEASON, "hi": parent.LAST_SEASON})
    df = df.merge(term, on=["season", "pid"], how="left")
    add = df.psos.fillna(0.0) * df.mpf_y.fillna(1.0) * parent.FULL_WEIGHT if "mpf_y" in df else 0.0
    last = pd.read_sql(text(LAST_QUERY_SQL.format(col=LAST_COL)), engine, params={"lo": parent.FIRST_SEASON, "hi": parent.LAST_SEASON})
    df = df.merge(last, on=["season", "pid"], how="left")
    df["y"] = df.rate_rest * parent.FULL_WEIGHT + add
    df["obs"] = df.rate * parent.FULL_WEIGHT + add
    return df


def tidy(df: pd.DataFrame) -> pd.DataFrame:
    # season_frame's join suffixes the rest-side columns `_rest`; the SOS merge
    # brings Torvik's season-end factor as `mpf` and collides with ours.
    df = df.rename(columns={"mpf_x": "mpf_obs", "mpf_rest": "mpf_rest", "mpf_y": "mpf_season"})
    return df


def fit_mpf_hat(train: pd.DataFrame):
    """kind -> (bin centres, mean remaining-games minutes factor) over prior bins."""
    out = {}
    for kind, sub in train.groupby("kind"):
        q = pd.qcut(sub.prior, N_BINS, duplicates="drop")
        b = sub.groupby(q, observed=True).agg(x=("prior", "mean"), m=("mpf_rest", "mean"))
        out[kind] = (b.x.to_numpy(), b.m.to_numpy())
    return out


def apply_mpf_hat(d: pd.DataFrame, table) -> np.ndarray:
    out = np.empty(len(d))
    for kind, idx in d.groupby("kind").indices.items():
        x, m = table[kind]
        out[idx] = np.interp(d.prior.to_numpy()[idx], x, m)
    return out


def fit_hist_hat(train: pd.DataFrame, prior_hat: np.ndarray):
    """Returners: mpf_rest ~ a + b * prior_hat + c * last_mpf, least squares."""
    m = (train.kind == "returner").to_numpy() & train.last_mpf.notna().to_numpy()
    X = np.column_stack([np.ones(m.sum()), prior_hat[m], train.last_mpf.to_numpy()[m]])
    coef, *_ = np.linalg.lstsq(X, train.mpf_rest.to_numpy()[m], rcond=None)
    return coef


def apply_hist_hat(d: pd.DataFrame, prior_hat: np.ndarray, coef) -> np.ndarray:
    last = d.last_mpf.to_numpy()
    use = (d.kind == "returner").to_numpy() & ~np.isnan(last)
    out = prior_hat.copy()
    out[use] = coef[0] + coef[1] * prior_hat[use] + coef[2] * last[use]
    return out


def closed_design(d: pd.DataFrame, with_last: bool) -> np.ndarray:
    prior = d.prior.to_numpy()
    cols = [np.ones(len(d)), np.maximum(prior, 0.0), np.maximum(-prior, 0.0)]
    if with_last:
        cols.append(d.last_mpf.to_numpy())
    return np.column_stack(cols)


def closed_groups(d: pd.DataFrame) -> dict[str, np.ndarray]:
    """The three cases the served code distinguishes."""
    ret = (d.kind == "returner").to_numpy()
    has = d.last_mpf.notna().to_numpy()
    return {"freshman": ~ret, "returner_last": ret & has, "returner_nolast": ret & ~has}


def fit_closed_hat(train: pd.DataFrame) -> dict[str, np.ndarray]:
    """The closed form shipped in compute_cam_rating: implied role is linear in
    the prior's positive and negative parts (CAM scales with minutes, so a large
    prior of either sign implies a regular), plus last season's MPG factor for a
    returner who has one."""
    out = {}
    for g, m in closed_groups(train).items():
        X = closed_design(train[m], g == "returner_last")
        out[g], *_ = np.linalg.lstsq(X, train.mpf_rest.to_numpy()[m], rcond=None)
    return out


def apply_closed_hat(d: pd.DataFrame, coef) -> np.ndarray:
    out = np.empty(len(d))
    for g, m in closed_groups(d).items():
        if m.any():
            out[m] = closed_design(d[m], g == "returner_last") @ coef[g]
    return np.maximum(out, ROLE_HAT_FLOOR)


ROLE_HAT_FLOOR = 0.3


def predict(d: pd.DataFrame, k: float, k_role: float, alpha: float, mpf_hat: np.ndarray) -> np.ndarray:
    gp = d.gp.to_numpy(dtype=float)
    prior = d.prior.to_numpy()
    if np.isfinite(k_role):
        v = parent.taper_weight(k_role, gp)
        role = v * mpf_hat + (1 - v) * d.mpf_obs.to_numpy()
        prior = prior * (role / mpf_hat) ** alpha
    w = parent.taper_weight(k, gp)
    return w * prior + (1 - w) * d.obs.to_numpy()


def fit(d: pd.DataFrame, mpf_hat: np.ndarray, alpha: float, role: bool, ks=None):
    y = d.y.to_numpy()
    grid = [(k, kr) for k in (ks or K_GRID) for kr in (K_ROLE_GRID if role else [np.inf])]
    return min(grid, key=lambda p: np.abs(predict(d, p[0], p[1], alpha, mpf_hat) - y).mean())


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", type=Path, default=None)
    ap.add_argument("--min-rest-pct", type=float, default=0.0)
    ap.add_argument(
        "--last-factor", choices=["mp_factor", "min_factor"], default="min_factor",
        help="last season's minutes factor for the history term: season Min%% or MPG",
    )
    args = ap.parse_args()

    global LAST_COL
    LAST_COL = args.last_factor
    df = tidy(load(get_engine(), args.min_rest_pct)).reset_index(drop=True)
    df = df[df.mpf_obs.notna() & df.mpf_rest.notna()].reset_index(drop=True)
    print(f"{len(df):,} player-checkpoints (remaining-games minutes floor {args.min_rest_pct}%)")

    chosen = {}
    variants = {
        "served": None,
        "fitted": (1.0, False),
        "role": (1.0, True),
        "role_half": (0.5, True),
        "served_role": "served_role",
        "served_role_hist": "served_role_hist",
        "served_role_closed": "served_role_closed",
    }
    preds = {v: np.full(len(df), np.nan) for v in variants}
    chosen.update({v: {} for v in variants})
    hat_all = np.full(len(df), np.nan)
    for season, train, test in folds(df.season, WALK_FROM):
        tr, te = df[train], df[test]
        table = fit_mpf_hat(tr)
        hat_tr, hat_te = apply_mpf_hat(tr, table), apply_mpf_hat(te, table)
        coef = fit_hist_hat(tr, hat_tr)
        hist_tr, hist_te = apply_hist_hat(tr, hat_tr, coef), apply_hist_hat(te, hat_te, coef)
        chosen.setdefault("hist_coef", {})[season] = [round(float(c), 3) for c in coef]
        ccoef = fit_closed_hat(tr)
        closed_tr, closed_te = apply_closed_hat(tr, ccoef), apply_closed_hat(te, ccoef)
        chosen.setdefault("closed_coef", {})[season] = {
            g: [round(float(c), 4) for c in v] for g, v in ccoef.items()
        }
        te_idx = np.flatnonzero(test.to_numpy())
        hat_all[te_idx] = hat_te
        for v, spec in variants.items():
            for kind in ("returner", "freshman"):
                mtr = (tr.kind == kind).to_numpy()
                mte = (te.kind == kind).to_numpy()
                if spec is None:
                    k, kr, alpha = SERVED_K[kind], np.inf, 1.0
                elif spec == "served_role":
                    k, alpha = SERVED_K[kind], 1.0
                    _, kr = fit(tr[mtr], hat_tr[mtr], alpha, True, ks=[k])
                elif spec in ("served_role_hist", "served_role_closed"):
                    k, alpha = SERVED_K[kind], 1.0
                    h_tr, h_te = (hist_tr, hist_te) if spec == "served_role_hist" else (closed_tr, closed_te)
                    _, kr = fit(tr[mtr], h_tr[mtr], alpha, True, ks=[k])
                    chosen[v].setdefault(kind, {})[season] = [k, None if not np.isfinite(kr) else kr]
                    preds[v][te_idx[mte]] = predict(te[mte], k, kr, alpha, h_te[mte])
                    continue
                else:
                    alpha, role = spec
                    k, kr = fit(tr[mtr], hat_tr[mtr], alpha, role)
                chosen[v].setdefault(kind, {})[season] = [k, None if not np.isfinite(kr) else kr]
                preds[v][te_idx[mte]] = predict(te[mte], k, kr, alpha, hat_te[mte])

    wf = (df.season >= WALK_FROM).to_numpy()
    res = df[wf].copy()
    res["mpf_hat"] = hat_all[wf]
    y = res.y.to_numpy()
    err = {v: np.abs(preds[v][wf] - y) for v in variants}
    for v in variants:
        res[v] = preds[v][wf]

    slices = {
        "all": np.ones(len(res), bool),
        "freshman": (res.kind == "freshman").to_numpy(),
        "returner": (res.kind == "returner").to_numpy(),
        "early (T<=5)": (res.t <= 5).to_numpy(),
        "role below projection (obs/hat < 0.8)": (res.mpf_obs / res.mpf_hat < 0.8).to_numpy(),
        "role above projection (obs/hat > 1.2)": (res.mpf_obs / res.mpf_hat > 1.2).to_numpy(),
        "prior >= 7, obs/hat < 0.8": ((res.prior >= 7) & (res.mpf_obs / res.mpf_hat < 0.8)).to_numpy(),
        "prior >= 7": (res.prior >= 7).to_numpy(),
        "freshman, prior >= 4, obs/hat < 0.8": (
            (res.kind == "freshman") & (res.prior >= 4) & (res.mpf_obs / res.mpf_hat < 0.8)
        ).to_numpy(),
        "freshman, prior >= 4, T in 3..8": (
            (res.kind == "freshman") & (res.prior >= 4) & res.t.between(3, 8)
        ).to_numpy(),
        "returner, prior >= 7, obs/hat < 0.8": (
            (res.kind == "returner") & (res.prior >= 7) & (res.mpf_obs / res.mpf_hat < 0.8)
        ).to_numpy(),
    }
    summary = {"min_rest_pct": args.min_rest_pct, "rows": int(wf.sum()), "chosen": chosen, "slices": {}}
    print("\nchosen [K, K_role] per fold:")
    for v in chosen:
        print(f"  {v:>9}: {json.dumps(chosen[v])}")

    base = err["served"]
    print(f"\n{'slice':>40} {'n':>7} " + " ".join(f"{v:>15}" for v in variants))
    for name, m in slices.items():
        row = {"n": int(m.sum())}
        cells = []
        for v in variants:
            e = err[v][m]
            z = 0.0 if v == "served" else gk.paired_z(e, base[m])
            bias = float((res[v].to_numpy()[m] - y[m]).mean())
            row[v] = {"mae": float(e.mean()), "z_vs_served": z, "bias": bias}
            cells.append(f"{e.mean():6.3f} {z:+5.1f}z" if v != "served" else f"{e.mean():6.3f}  (base)")
        summary["slices"][name] = row
        print(f"{name:>40} {m.sum():7d} " + " ".join(f"{c:>15}" for c in cells))

    print("\nbias (pred - actual) by slice:")
    for name, row in summary["slices"].items():
        print(f"{name:>40} " + " ".join(f"{v}={row[v]['bias']:+.2f}" for v in variants))

    by_season = {}
    for s in sorted(res.season.unique()):
        m = (res.season == s).to_numpy()
        by_season[int(s)] = {v: float(err[v][m].mean() - base[m].mean()) for v in variants if v != "served"}
    summary["by_season_delta_vs_served"] = by_season
    print("\nper-season MAE delta vs served:")
    for s, d in by_season.items():
        print(f"  {s}: " + " ".join(f"{v}={x:+.4f}" for v, x in d.items()))

    print("\nby checkpoint (MAE):")
    summary["by_checkpoint"] = {}
    for t in parent.CHECKPOINTS:
        m = (res.t == t).to_numpy()
        d = {v: float(err[v][m].mean()) for v in variants}
        summary["by_checkpoint"][str(t)] = d
        print(f"  T={t:2d} n={m.sum():6d} " + " ".join(f"{v} {x:.3f}" for v, x in d.items()))

    pooled = fit_closed_hat(df[df.season <= parent.LAST_SEASON])
    summary["closed_coef_all_seasons"] = {g: [float(c) for c in v] for g, v in pooled.items()}
    print("\nclosed-form implied role, fitted on every season (the served constants):")
    for g, v in pooled.items():
        print(f"  {g:>16}: " + ", ".join(f"{c:.4f}" for c in v))

    out = args.out or (EVAL_DIR / f"cam_role_aware_prior_{dt.date.today():%Y%m%d}_summary.json")
    out.write_text(json.dumps(summary, indent=2, default=str) + "\n")
    print(f"\nwrote {out}")


if __name__ == "__main__":
    main()
