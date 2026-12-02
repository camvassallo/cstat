"""The nightly's Rust RAPM fit and `rapm.py` solve the same ridge.

`crates/cstat-core/src/rapm.rs` ports `rapm.py`'s pooled fit so prod can
refit the season being played. Its `matches_sklearn_ridge` test pins
coefficients on a synthetic fixture; this file builds the identical fixture,
runs `rapm.fit_window` on it, and checks it lands on the same numbers. If
either side changes the model (columns, weights, centering, decay), one of the
two tests fails.

    python test_rapm_parity.py            # check
    python test_rapm_parity.py --print    # regenerate the Rust constants

Database-free.
"""

from __future__ import annotations

import sys
import uuid
from functools import partial

import pandas as pd

import rapm

MASK = (1 << 64) - 1
DECAY = 0.7
LAMBDA = 50.0


def pid(i: int) -> str:
    return str(uuid.UUID(int=i))


def fixture():
    """Mirror of `fixture()` in rapm.rs, draw for draw."""
    state = 0x9E3779B97F4A7C15

    def nxt():
        nonlocal state
        state ^= (state << 13) & MASK
        state ^= state >> 7
        state ^= (state << 17) & MASK
        return state

    rows = []
    for k in range(400):
        season = 2025 + k % 2
        team_a = [13, 2, 3, 4, 5, 6] if season == 2026 else [1, 2, 3, 4, 5, 6]
        team_b = list(range(7, 13))
        drop_a = nxt() % 6
        drop_b = nxt() % 6
        la = [p for i, p in enumerate(team_a) if i != drop_a]
        lb = [p for i, p in enumerate(team_b) if i != drop_b]
        off, dfn = (la, lb) if k % 4 < 2 else (lb, la)
        poss = 1 + nxt() % 6
        pts = nxt() % (2 * poss + 2)
        rows.append({
            "season": season,
            "lineup_key": "|".join(sorted(pid(p) for p in off)),
            "opp_key": "|".join(sorted(pid(p) for p in dfn)),
            "home_offense": int(k % 3 == 0),
            "points_for": float(pts),
            "possessions_for": float(poss),
            "stints": 1,
        })
    df = pd.DataFrame(rows)
    df["y"] = 100.0 * df["points_for"] / df["possessions_for"]
    frames = {s: g.drop(columns="season").reset_index(drop=True)
              for s, g in df.groupby("season")}
    # Player 13 is player 1's next-season id (same natstat id).
    pid2career = {pid(i): pid(i) for i in range(1, 13)}
    pid2career[pid(13)] = pid(1)
    return frames, pid2career


def fit(tol=None):
    frames, careers = fixture()
    original = rapm.Ridge
    if tol is not None:
        rapm.Ridge = partial(original, tol=tol)
    try:
        # Capture the intercept and HCA, which fit_window only prints.
        captured = {}
        o, d, _, _ = _fit_capturing(frames, careers, captured)
    finally:
        rapm.Ridge = original
    return o, d, captured, careers


def _fit_capturing(frames, careers, captured):
    real_ridge = rapm.Ridge

    def make(*a, **kw):
        model = real_ridge(*a, **kw)
        real_fit = model.fit

        def fit_and_keep(x, y, sample_weight=None):
            out = real_fit(x, y, sample_weight=sample_weight)
            captured["intercept"] = model.intercept_
            captured["home"] = model.coef_[-1]
            return out

        model.fit = fit_and_keep
        return model

    rapm.Ridge = make
    try:
        return rapm.fit_window(frames, [2025, 2026], DECAY, LAMBDA, careers)
    finally:
        rapm.Ridge = real_ridge


def main() -> int:
    if "--print" in sys.argv:
        o, d, cap, careers = fit(tol=1e-12)
        print(f"    const EXPECTED_INTERCEPT: f64 = {float(cap['intercept'])!r};")
        print(f"    const EXPECTED_HOME: f64 = {float(cap['home'])!r};")
        print("    const EXPECTED: &[(u128, f64, f64)] = &[")
        for i in range(1, 13):
            c = careers[pid(i)]
            print(f"        ({i}, {float(o[c])!r}, {float(d[c])!r}),")
        print("    ];")
        return 0

    expected = parse_rust_constants()
    # rapm.fit_window as shipped, solved to a tight tolerance: this checks the
    # two fit the same model, not how far either solver happens to converge.
    o, d, cap, careers = fit(tol=1e-12)
    worst = 0.0
    for i, eo, ed in expected["players"]:
        c = careers[pid(i)]
        worst = max(worst, abs(o[c] - eo), abs(d[c] - ed))
    worst = max(worst, abs(cap["intercept"] - expected["intercept"]),
                abs(cap["home"] - expected["home"]))
    # Both solve to ~1e-10, so any real model difference is far above this.
    if worst > 1e-6:
        print(f"FAIL: rapm.py differs from rapm.rs constants by {worst:.2e}")
        return 1
    print(f"ok: rapm.py matches rapm.rs fixture (max diff {worst:.2e})")
    return 0


def parse_rust_constants():
    import pathlib
    import re

    src = (pathlib.Path(__file__).resolve().parent.parent
           / "crates/cstat-core/src/rapm.rs").read_text()
    num = r"(-?[0-9.]+(?:e-?[0-9]+)?)"
    intercept = float(re.search(rf"EXPECTED_INTERCEPT: f64 = {num};", src)[1])
    home = float(re.search(rf"EXPECTED_HOME: f64 = {num};", src)[1])
    block = re.search(r"EXPECTED: &\[\(u128, f64, f64\)\] = &\[(.*?)\];", src, re.S)[1]
    players = [(int(a), float(b), float(c))
               for a, b, c in re.findall(rf"\((\d+), {num}, {num}\)", block)]
    if len(players) != 12:
        raise SystemExit(f"expected 12 fixture players in rapm.rs, found {len(players)}")
    return {"intercept": intercept, "home": home, "players": players}


if __name__ == "__main__":
    raise SystemExit(main())
