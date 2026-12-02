# CamPom: Player Valuation Methodology

CamPom is cstat's composite player-valuation metric. It refines Barttorvik's GBPM into a usage-, minutes-, sample-, and schedule-adjusted score that's contextualized by a player's role on their team. It's the canonical player ranking surfaced across the site (see ROADMAP §4f) and feeds the game-prediction model as a roster aggregate.

This document describes what the metric is, how it's calculated, and why each adjustment exists. Implementation lives (or will live, per Phase 4f) in `crates/cstat-core/src/compute.rs`.

## Data Source

All inputs come from the `torvik_player_stats` table (one row per player per season; populated by `cstat-ingest torvik --year YYYY`). The columns CamPom reads:

| CamPom term | `torvik_player_stats` column | Notes |
|-------------|-----------------------------|-------|
| GP | `games_played` | Games played |
| MP | `minutes_per_game` | Minutes per game |
| Min% | derived | Player share of team minutes (0–100). Derive as `total_minutes / (team_games × 40 × 5) × 100`, joining `team_season_stats` for team games. |
| USG | `usage_rate` | Usage rate (% of team possessions) |
| OGBPM | `ogbpm` | Offensive game-based plus/minus |
| DGBPM | `dgbpm` | Defensive game-based plus/minus |
| GBPM | `gbpm` | Total GBPM (= ogbpm + dgbpm) |
| OBPM / DBPM | `obpm` / `dbpm` | Box plus/minus components (used in the supplementary `bpm_adj`) |
| Conference | `conf` | Conference abbreviation |

A reference dataset (computed externally for 2026, all CamPom intermediates and finals included) is at `docs/campom_2026_baseline.csv` — used as the parity gate before iterating on the formulas.

### Why GBPM, not BPM

Barttorvik provides two separate plus/minus systems:

- **BPM** (`obpm`, `dbpm`, `bpm`) — derived entirely from the box score, same conceptual framework as Basketball Reference BPM.
- **GBPM** (`ogbpm`, `dgbpm`, `gbpm`) — incorporates on/off court data and lineup-level information beyond the box score.

GBPM is generally more reliable, especially for defense, because it captures contributions that don't show up in the box. CamPom uses GBPM as the primary input. BPM-based equivalents are computed for reference only (see `adj_bpm2` below).

## Season Constants

Three constants are computed per season from the full `torvik_player_stats` cohort, then held fixed for that season's calculations:

```
mean_mp      = AVG(minutes_per_game) across all players
mean_min_per = AVG(Min%)            across all players
usg_ref      = 17.87357708          # fixed across seasons; ≈ population mean usage
```

2026 values:

| Constant | Value |
|----------|-------|
| `mean_mp` | 17.2242 |
| `mean_min_per` | 36.6563 |
| `usg_ref` | 17.8736 |

## Step 1: Usage-Adjusted GBPM (`adj_gbpm`)

```
usg_ratio = USG / 17.8736

adj_gbpm = OGBPM × (usg_ratio ^ 0.7)
         + DGBPM × (1 − 0.1 × usg_ratio)
```

The core adjustment. Scales each GBPM component by how much of the offense the player is responsible for.

### Offensive side — `OGBPM × (USG / 17.8736)^0.7`

A player who produces 5.0 OGBPM at 30% usage is doing something harder than a player who produces 5.0 OGBPM at 12% usage — the first is creating offense on nearly a third of possessions; the second on a fraction. The 0.7 exponent applies diminishing returns so the adjustment isn't linear: 20→30 usage is worth more than 10→20, but the gap narrows.

| Usage | Multiplier on OGBPM |
|-------|---------------------|
| 10% | 0.665× |
| 15% | 0.893× |
| 17.9% (reference) | 1.000× |
| 20% | 1.077× |
| 25% | 1.266× |
| 30% | 1.441× |
| 35% | 1.604× |

### Defensive side — `DGBPM × (1 − 0.1 × USG / 17.8736)`

Defensive plus/minus metrics can be slightly inflated for high-usage players, primarily through rebounding volume. The correction is deliberately mild — even at 35% usage, the multiplier only drops to 0.80×. The belief baked in: defensive contributions are mostly real, but deserve a small haircut for high-usage players.

| Usage | Multiplier on DGBPM |
|-------|---------------------|
| 10% | 0.944× |
| 17.9% (reference) | 0.900× |
| 25% | 0.860× |
| 30% | 0.832× |
| 35% | 0.804× |

### Why not raw GBPM?

Raw GBPM treats a 12%-usage role player and a 30%-usage primary creator equivalently if their on/off numbers match. But the high-usage player is doing more — carrying a bigger load, creating more of the team's offense. Without the adjustment, role players and low-usage bigs who benefit from playing alongside good creators rank alongside genuine primary options.

### BPM equivalent (reference only)

```
adj_bpm2 = OBPM × (usg_ratio ^ 0.7) + DBPM × (1 − 0.1 × usg_ratio)
```

Same formula structure applied to box-score BPM. Useful for comparing how much the BPM and GBPM systems diverge for a given player.

## Step 2: Minutes Factors

Two volume factors. Both use a square-root exponent so that minutes matter but don't dominate.

### `min_factor` — raw minutes per game

```
min_factor = (MP / mean_mp) ^ 0.5
```

Directly reflects how much court time the player got per game.

| MPG | `min_factor` |
|-----|-------------|
| 5 | 0.539 |
| 10 | 0.762 |
| 15 | 0.933 |
| 20 | 1.078 |
| 25 | 1.205 |
| 30 | 1.320 |
| 35 | 1.426 |

### `mp_factor` — share of team minutes

```
avail     = games_played / team_games          (team_games = most games any of the team's players played)
mp_factor = (Min% / mean_min_per) ^ 0.5 / sqrt(max(avail, 0.7))
```

The **pace-neutral** version. A player who plays 70% of available minutes gets the same `mp_factor` whether their team plays 65 or 75 possessions per game.

**CAM measures how good a player is when he plays.** Min% is a share of the team's *season* minutes, so a player who misses games loses on it for time he was not on the floor, and loses again on the games-played shrink below. The availability term undoes the first of those, for availability down to 70% (`CAMPOM_AVAILABILITY_FLOOR`), so a player who missed games is rated on his role in the games he played. A player who played every game is untouched; a player out for more than 30% of the season keeps the part of the penalty beyond that, and still carries the GP shrink. Measured over 2015-2026 (`training/experiments/experiment_cam_injury_minutes_factor.py`, variant D_0.7): next-season per-possession value predicted 0.55% better (all ten seasons), consensus All-Americans ranked better (NDCG@25 0.720 vs 0.713, 8 of 12 seasons), next-season team attribution of the prior roster unchanged (R² 0.7154 vs 0.7155). Same-season attribution drops slightly (0.9614 vs 0.9639), which is the point: a player who missed a third of the season did contribute less to it, and CAM no longer says he is worse for it. Switching to MPG for everyone, or for players below a games threshold, bought more year-over-year accuracy but lost team attribution. Retrained through the whole projection tree on 2026-12-01, the served team projection is a tie (walk-forward 5.396 vs 5.400 against a same-data control, paired z −0.85; top 25 z +0.59). The point-in-time CamPom the game models read averages minutes over games played, so it never carried the penalty and is unchanged. Before this, #414 described the double penalty; Marcus Sasser 2022 and Markelle Fultz 2017 (25 of 32 games, 14.5 → 16.2) are the kind of season it moves.

For a player who played every game (`avail` = 1); one who missed games is lifted by up to 1/sqrt(0.7) ≈ 1.195:

| Min% | `mp_factor` |
|------|------------|
| 20% | 0.739 |
| 40% | 1.045 |
| 60% | 1.279 |
| 80% | 1.477 |
| 90% | 1.567 |

### Why two factors?

They correlate at ~96.5% but diverge for tempo outliers. A player on a fast-tempo team might average 32 MPG but only 68% of team minutes (more possessions, more rotation), so `min_factor > mp_factor`. Slow-tempo teams show the reverse.

`mp_factor` is used in the primary ranking (`cam_gbpm`) because it isolates the player's role on their team from the team's pace of play. `min_factor` powers the secondary ranking (`min_adj_gbpm`) for a raw-minutes view.

### Why `^0.5`?

Square root creates a moderate volume reward. A 35-MPG player gets 1.43×, not 2.03× (which linear scaling would give). Prevents 40-minute ironmen from dominating purely on playing time, while still giving meaningful credit for being on the floor more.

## Step 3: GP Shrinkage (`gp_weight`)

```
gp_weight = GP / (GP + 8)
```

Bayesian shrinkage on games played. Without it, a player who plays 2 games and goes off in both could rank ahead of a 35-game starter. The standard deviation of raw GBPM is ~87 for 1-game players vs ~4 for 20+ game players — the underlying signal is catastrophically noisier for small samples.

The constant `k = 8` controls how aggressively small samples are penalized:

| GP | `gp_weight` | Interpretation |
|----|------------|----------------|
| 1 | 0.111 | ~11% credit |
| 3 | 0.273 | ~27% |
| 5 | 0.385 | ~39% |
| 8 | 0.500 | half-life |
| 15 | 0.652 | ~65% |
| 20 | 0.714 | ~71% |
| 30 | 0.789 | ~79% |
| 35 | 0.814 | ~81% |

### Why `k = 8`?

Judgment call. At `k = 8`, a player needs ~8 games to get half credit and ~30 to get ~80%. Aggressive enough to knock out 1–3 game flukes, gentle enough that a 15-game player (e.g., partial-season injury) still gets meaningful representation. To be more conservative, raise `k` to 12; to trust smaller samples more, lower it to 5.

### The rating shown while a season is played

GP shrinkage pulls every player toward zero, which reads as a replacement. After one game it multiplies everyone by 0.11, so nobody can reach a tier and the top of the board is whoever had the best night. That is the right shrinkage for a player with no other information (the factor tracks how much of an early rate carries forward), but it is a poor number to show when the player has a projection.

So the site shows `torvik_player_stats.cam_rating` while a season is in progress, and `cam_gbpm_v3_psos` is unchanged underneath it:

```
w      = (K/(K+GP) − K/(K+32)) / (1 − K/(K+32))     K = 30 (20 for a freshman), floored at 0
rating = w × projection + (1 − w) × (adj_gbpm + 0.15 × SOS) × mp_factor × 0.8
```

| GP | Projection share | Freshman |
|----|------------------|----------|
| 1 | 94% | 92% |
| 5 | 72% | 68% |
| 10 | 52% | 46% |
| 20 | 22% | 19% |
| 32 | 0% | 0% |

The 0.8 is the weight of a full season, `32/(32+8)`, which keeps the observed half on the scale of the tiers. SOS reads opponents' blended ratings by the same weight, because a raw AdjEM after one game is mostly that game.

`cam_rating` is NULL, and every reader falls back to the stat, for a finished season, a player with 32 or more games, and a player with no projection. So a finished season is exactly the stat. No model reads `cam_rating`: it is the same display boundary as the team ratings, whose raw columns stay underneath the blend.

**A player with no Torvik row shows his projection.** Torvik counts games between Division I teams, so a team that opens against a non-D1 opponent has no row yet. `player_season_stats.projected_cam` holds his projection until his first counted game, and is NULL in a finished season. He has no `torvik_pid`, so he is matched by name on his team or by the recruit link, and a match must be one player to one projection, both ways, so an ambiguous one stays blank rather than risk another player's number.

**The team ratings follow the same rule.** Both use `compute::tapered_prior_weight` and both reach what happened at a full season. K differs (30 here, 12 for teams) because one player's game says less than one team's. 30 is a choice, not the accuracy optimum: on a wider grid the fit lands at 100–120, about 0.01 MAE better on remaining games, all of it from the eighth game on. 30 keeps the number responsive to what a player is doing, Freshmen, whose projection comes from a recruit profile rather than a college season, are the one group that fits a different K: 15–30 is a tie for them, and they use 20 (`CAM_FRESHMAN_PRIOR_GAMES`) so their number follows their games sooner. Splitting K by any other player type (transfer, class, projection tier, minutes, archetype) changes nothing (`training/experiments/experiment_cam_prior_group_k.py`). The taper costs at most 0.06 MAE on remaining games and nothing in the first weeks. Fit and comparisons: `training/experiments/experiment_cam_preseason_prior.py`.

**The projection is rescaled to the role he is playing.** A projection is a full-season CAM, and CAM multiplies the rate by the minutes factor, so a projection of 12 is a projection of a starter. A projected starter who comes off the bench used to keep most of that projection, role and all, for weeks. Now the prior is multiplied by `role / implied`: `implied` is the minutes factor the projection assumes (`compute::cam_implied_role`: linear in the prior's positive and negative parts, since a strongly negative projection is also a regular's, plus last season's MPG factor for a returner), and `role` moves from it to the player's observed MPG factor on a fast taper (`CAM_ROLE_PRIOR_GAMES` = 5: 42% of the implied role left after five games, 23% after ten). The rate half still blends on the 30 / 20 curve. Both sides read MPG, not Min%, so missed games do not cut the prior a second time (#414). A returner with no row last season keeps the prior unscaled. The O and D halves split the rescaled prior around last season's O−D gap scaled by the same ratio, so a bench player's halves keep their shape. Walk-forward 2021–2026 on remaining games with no minutes floor: pooled MAE 2.543 → 2.536 (z −15.7), better in all six seasons and at every checkpoint, most in the first five games; freshmen projected 4+ playing well under the implied role 4.01 → 3.64. The experiment's usual 25% remaining-minutes floor hides this entirely, because it drops every player who stays on the bench (`training/experiments/experiment_cam_role_aware_prior.py`).

### Why not just filter by minimum GP?

A hard cutoff is binary (a 14-GP player gets nothing, a 15-GP player gets full credit). Shrinkage is continuous — a 10-game player with monster numbers still appears in the rankings, appropriately discounted.

## Step 4: Conference Strength of Schedule (`sos_adj`)

This adjustment accounts for the quality of competition a player faced. Its purpose is specifically **portal valuation** — projecting how a player's production would translate to a different conference.

### Step 4a: Compute conference quality scores

```
-- Restrict to stable estimates only
stable = torvik_player_stats WHERE games_played >= 20 AND season = <year>

conf_quality = AVG(adj_gbpm) per conf, over stable
overall_mean = AVG(adj_gbpm) over stable
conf_sos     = conf_quality - overall_mean
```

Each conference gets a score reflecting how good its players are on average. Positive = above average; negative = below.

### Step 4b: Apply to each player

```
sos_adj      = conf_sos[player.conf] × 0.5
adj_gbpm_sos = adj_gbpm + sos_adj
```

The 0.5 multiplier is the "transfer rate" — the fraction of conference quality gap attributed to opponent-quality effects on the player's stats.

### 2026 conference SOS table

Generated from the `docs/campom_2026_baseline.csv` reference dataset, sorted strongest to weakest:

| Conference | Raw SOS | Applied (×0.5) |
|-----------|---------|----------------|
| SEC | +3.920 | +1.960 |
| Big Ten | +3.756 | +1.878 |
| Big 12 | +3.557 | +1.779 |
| ACC | +3.209 | +1.605 |
| Big East | +3.081 | +1.540 |
| MWC | +1.567 | +0.783 |
| WCC | +1.197 | +0.598 |
| A-10 | +1.157 | +0.579 |
| American | +0.591 | +0.296 |
| MVC | +0.457 | +0.228 |
| C-USA | −0.280 | −0.140 |
| Ivy | −0.445 | −0.223 |
| Big West | −0.450 | −0.225 |
| CAA | −0.623 | −0.311 |
| WAC | −0.706 | −0.353 |
| MAC | −0.706 | −0.353 |
| Big Sky | −0.818 | −0.409 |
| Southland | −0.883 | −0.441 |
| Horizon | −0.922 | −0.461 |
| Big South | −1.128 | −0.564 |
| Sun Belt | −1.225 | −0.613 |
| Summit | −1.524 | −0.762 |
| Southern | −1.886 | −0.943 |
| ASUN | −1.988 | −0.994 |
| MAAC | −2.090 | −1.045 |
| OVC | −2.501 | −1.250 |
| Patriot | −2.537 | −1.268 |
| SWAC | −2.677 | −1.339 |
| NEC | −3.038 | −1.519 |
| America East | −3.286 | −1.643 |
| MEAC | −4.384 | −2.192 |

These should be recomputed at the start of each season's compute pipeline run, not hardcoded — the table here is a snapshot.

### Why 0.5 and not 1.0?

Not all of a conference quality gap translates to individual performance when a player changes environments. Scheme fit, role changes, adjustment periods, and the difference between "average opponent quality" and "specific matchups" all reduce the effect. At 1.0, you're saying a MEAC player's numbers are fully explained by bad competition — overstated. At 0.5, roughly half the gap is competition-driven and half is real.

### Tuning the transfer rate

For more aggressive portal valuation (stronger belief that conference strength matters), increase to 0.6. For more conservative projections (trusting raw production more), decrease to 0.4. **Empirically calibrating this against historical transfer outcomes is the highest-priority improvement** — see ROADMAP §4f.

## Step 5: Supplementary Metric `bpm_adj`

```
bpm_adj = (2 × USG − OBPM − DBPM) × min_factor
```

Diagnostic only — not used in the composite rankings. Measures the gap between a player's usage and their BPM efficiency, scaled by minutes. High value = the player's usage exceeds their BPM production (using a lot of possessions without converting them into plus/minus value). Negative = more efficient than their usage would suggest.

## Final Composite Columns

Three tiers, each building on the previous. All three are computed and stored.

### Original (no GP or SOS adjustment)

```
cam_gbpm     = adj_gbpm × mp_factor
min_adj_gbpm = adj_gbpm × min_factor
```

Pure rate-times-volume. Useful for evaluating per-minute production quality, but vulnerable to small-sample noise and conference strength differences.

### v2: GP-Adjusted

```
cam_gbpm_v2     = adj_gbpm × mp_factor × gp_weight
min_adj_gbpm_v2 = adj_gbpm × min_factor × gp_weight
```

Adds reliability weighting. Recommended for **conference-neutral** analysis — comparing players within the same league, or when you want raw production without SOS opinions baked in.

### v3: SOS + GP-Adjusted (Portal Valuation)

```
cam_gbpm_v3     = adj_gbpm_sos × mp_factor × gp_weight
min_adj_gbpm_v3 = adj_gbpm_sos × min_factor × gp_weight
```

The full model. SOS is applied to `adj_gbpm` before the minutes and GP factors, so it scales with playing time. Recommended for **portal valuation** and used as the canonical site-wide player ranking (default sort on the Players tab and team rosters per ROADMAP §4f).

### Offensive / defensive splits

The o-side and d-side components of `adj_gbpm` are computed separately inside Step 1 already. cstat stores them as first-class outputs at every tier:

```
cam_o_gbpm     = OGBPM × usg_ratio^0.7        × mp_factor
cam_d_gbpm     = DGBPM × (1 − 0.1×usg_ratio) × mp_factor
cam_gbpm       = cam_o_gbpm + cam_d_gbpm

cam_o_gbpm_v2  = ... × gp_weight
cam_d_gbpm_v2  = ... × gp_weight

cam_o_gbpm_v3  = (OGBPM × usg_ratio^0.7        × mp_factor + sos_o_share) × gp_weight
cam_d_gbpm_v3  = (DGBPM × (1 − 0.1×usg_ratio) × mp_factor + sos_d_share) × gp_weight
```

Where `sos_o_share` and `sos_d_share` split the SOS adjustment between offense and defense by **magnitude shares** — `|adj_o| / (|adj_o| + |adj_d|)` — bounded [0, 1] so the halves always sum exactly to the net. (The first implementation used *signed* shares, `adj_o / adj_gbpm`, which explode when a player's halves nearly cancel — fixed 2026-06-12, see "O/D Decomposition" below.)

## Worked Example 1 — Flory Bidunga (Kansas, B12)

Inputs from `torvik_player_stats`:

| Field | Value |
|-------|-------|
| games_played | 35 |
| minutes_per_game (MP) | 31.55 |
| Min% (derived) | 78.3 |
| usage_rate | 19.6 |
| ogbpm | 4.2958 |
| dgbpm | 5.0538 |
| conf | B12 |

**Step 1 — usage adjustment:**

```
usg_ratio = 19.6 / 17.8736 = 1.0966
o_mult    = 1.0966 ^ 0.7    = 1.0667
d_mult    = 1 − 0.1 × 1.0966 = 0.8903

adj_gbpm  = 4.2958 × 1.0667 + 5.0538 × 0.8903 = 9.0818
```

Offensive side gets a small boost (slightly above-average usage); defensive side gets a small haircut. Net result: `adj_gbpm = 9.08` vs raw `gbpm = 9.35`.

**Step 2 — minutes factors:**

```
min_factor = (31.55 / 17.2242) ^ 0.5 = 1.3535
mp_factor  = (78.3  / 36.6563) ^ 0.5  = 1.4615
```

Both well above 1.0 — starter playing big minutes.

**Step 3 — GP shrinkage:**

```
gp_weight = 35 / (35 + 8) = 0.8140
```

Full-season player; ~81% credit (near asymptotic max).

**Step 4 — SOS:**

```
conf_sos[B12] = +3.557
sos_adj       = 3.557 × 0.5 = +1.779
adj_gbpm_sos  = 9.082 + 1.779 = 10.860
```

Big 12 is a strong conference. Bidunga gets +1.78 points of credit for the opposition quality.

**Final composites:**

```
cam_gbpm     =  9.082 × 1.462         = 13.272
cam_gbpm_v2  =  9.082 × 1.462 × 0.814 = 10.803
cam_gbpm_v3  = 10.860 × 1.462 × 0.814 = 12.920
```

## Worked Example 2 — Dior Johnson (Tarleton State, WAC)

Shows how SOS and usage adjustments interact for a high-usage mid-major player — the type of prospect where CamPom diverges most from recruiting-pedigree rankings.

| Field | Value |
|-------|-------|
| games_played | 19 |
| minutes_per_game (MP) | 26.31 |
| Min% (derived) | 43.6 |
| usage_rate | 36.5 |
| ogbpm | 9.3729 |
| dgbpm | 0.1415 |
| conf | WAC |

**Step 1 — usage adjustment:**

```
usg_ratio = 36.5 / 17.8736 = 2.0420
o_mult    = 2.0420 ^ 0.7    = 1.7082
d_mult    = 1 − 0.1 × 2.0420 = 0.7958

adj_gbpm  = 9.3729 × 1.7082 + 0.1415 × 0.7958 = 15.5628
```

Extremely high usage (36.5%) earns a massive offensive multiplier — `ogbpm` of 9.37 scales up to 16.01 after adjustment. Near-zero `dgbpm` barely matters either way. The system is recognizing that carrying 36.5% of your team's possessions while maintaining strong efficiency is very hard to do.

**Step 2 — minutes and GP factors:**

```
mp_factor = (43.6 / 36.6563) ^ 0.5 = 1.0907
gp_weight = 19 / (19 + 8)          = 0.7037
```

Modest minutes share; meaningful GP penalty (only 19 games).

**Step 3 — with and without SOS:**

```
cam_gbpm_v2 = 15.563 × 1.091 × 0.704 = 11.944    (no SOS)

conf_sos[WAC] = −0.706
sos_adj       = −0.706 × 0.5 = −0.353
adj_gbpm_sos  = 15.563 − 0.353 = 15.210
cam_gbpm_v3   = 15.210 × 1.091 × 0.704 = 11.673  (with SOS)
```

The WAC SOS adjustment is modest — only −0.35 off `adj_gbpm`. Despite playing in a weaker conference, Johnson's extreme usage and strong efficiency still project him as an elite portal target.

## Interpretation Guide

What does a `cam_gbpm_v3` value mean? Roughly: a high-impact starter who, accounting for usage, minutes share, sample reliability, and conference difficulty, projects as a top-N player nationally in terms of total contribution.

Typical 2026 ranges:

| Tier | `cam_gbpm_v3` | Example players |
|------|--------------|-----------------|
| Elite | 20+ | Cameron Boozer |
| All-Conference | 15–20 | AJ Dybantsa, Yaxel Lendeborg, Zuby Ejiofor |
| Quality starter | 10–15 | Braden Smith, Nick Martinelli, Aday Mara |
| Rotation player | 5–10 | Solid contributors at power-conference level |
| Replacement | 0–5 | Below-average contributors |
| Negative value | < 0 | Actively hurting the team when on court |

## Tunable Parameters

All constants are kept as named values in the compute pipeline so each experiment is a one-PR change (per ROADMAP §4f's iteration plan).

| Parameter | Current value | Controls | Raise to… | Lower to… |
|-----------|--------------|----------|-----------|-----------|
| `offense_exponent` | 0.7 | How aggressively high-usage offense is rewarded | Reward stars more | Trust low-usage players more |
| `defense_discount` | 0.1 | High-usage defensive penalty | Penalize harder | Trust DGBPM at face value |
| `usg_ref` | 17.87 | Neutral usage point (multiplier ≈ 1.0) | Shift neutral up | Shift neutral down |
| `minutes_exponent` | 0.5 (sqrt) | How much playing time matters vs rate | Let minutes dominate | More of a pure rate stat |
| `gp_k` | 8 | Games for half credit | Penalize small samples harder | Trust small samples more |
| `sos_transfer_rate` | 0.5 | How much conference strength adjusts individual stats | Weight opponent quality more (portal projection) | Trust raw production more (in-conference comparison) |

These constants are the inputs to the parameter sweep described in ROADMAP §4f, where the predict model serves as the fitness function.

## Known Limitations

These motivate the iteration ideas in ROADMAP §4f.

1. **Conference-level SOS is coarse.** A team in a weak conference with a brutal non-conference schedule gets the same adjustment as a team in the same conference that played cupcakes. cstat already computes minutes-weighted opponent adj-efficiency per player (`player_strength_of_schedule`); swapping that in for `conf_sos × 0.5` is a strict upgrade.
2. **No positional adjustment.** A 6'1" guard and a 6'10" center with identical `cam_gbpm_v3` rank the same, even though their positional scarcity and role versatility differ.
3. **Single-season snapshot.** No multi-year development trajectory, no regression to mean, no age curves.
4. **The SOS transfer rate (0.5) is an assumption.** Not empirically calibrated against historical portal outcomes. Calibrating against actual transfer-and-replay data is the highest-leverage improvement.
5. **Injury context is invisible.** A player with 10 GP because of a torn ACL looks the same as a walk-on with 10 garbage-time appearances. GP shrinkage penalizes both equally.
6. **Defensive GBPM is inherently noisier than offensive GBPM.** The system trusts it at nearly face value (only a mild usage discount). More aggressive defensive skepticism — or weighting offensive and defensive components differently — could improve predictive accuracy.
7. **Role context is only USG.** Usage is one axis of role. A 30%-usage primary scorer and a 30%-usage point guard play different roles; usage alone treats them identically. Layering in shot diet, playmaking rates, and defensive specialty would make CamPom genuinely role-aware (planned in §4f).

## Cross-References

- `crates/cstat-core/src/compute.rs` — implementation lives here (planned in Phase 4f)
- `docs/campom_2026_baseline.csv` — externally-computed 2026 reference dataset; used as the parity gate in §4f before iteration
- ROADMAP.md §4f — full rollout plan: implement → validate against the baseline → iterate (predict-model fitness function, hyperparameter grid search, role-context extensions) → ship to API + tables across the site
- `migrations/008_torvik_player_stats.sql` — schema for the input table
- `docs/torvik-api-guide.md` — how the input data is fetched and parsed

## O/D Decomposition: the SOS-allocation fix + surfacing (2026-06-12)

`cam_o_gbpm_v3*` / `cam_d_gbpm_v3*` decompose each CamPom tier into offensive
and defensive halves (`cam_o + cam_d = campom`; `cam_d` is positive-good,
defensive value added).

**The signed-share bug (fixed 2026-06-12).** The original v3/v3_psos split
allocated the SOS adjustment proportional to each side's *signed* share of
`adj_gbpm` (`sos_adj * adj_o / adj_gbpm`). Whenever a player's halves nearly
cancel (`adj_gbpm ≈ 0`), the ratio explodes in opposite directions: tails to
±17,558 on corrupt-minutes rows, but the damage extended far below — Myles
Rice (Maryland 2026, ogbpm −2.2, net +1.4) read **O +23.6 / D −22.2**,
"second-best offensive player in the nation," entirely from a ±6 SOS term
divided by a 0.4 net. Hundreds of low-|net| players were affected; the net
was always sane (the halves cancel by construction). The pre-surfacing spot
check caught it. **Fix (compute.rs):** SOS is now allocated by **magnitude
shares** — `|adj_o| / (|adj_o| + |adj_d|)` — bounded [0, 1], identical to
the signed share whenever both halves carry the net's sign (i.e. for every
player the old split was ever sane for), still summing exactly to the net,
with a 50/50 fallback only when both halves are ~0. Post-fix the
leaderboards are face-valid: CPO top = Boozer / Dybantsa / Acuff / Philon;
CPD top = Hoiberg / Maliq Brown / Mara / Tugler. Net CamPom is untouched
by the fix.

**Serving rule (belt-and-suspenders).** The API exposes the split as
`campom_o` / `campom_d` inside a **±30 sanity envelope** (`abs(cam_o) <= 30
AND abs(cam_d) <= 30`, gated jointly). Post-fix nothing should ever trip it
(best legit split on record: Zach Edey 2024, O +26.6) — it guards against
future formula regressions and the handful of corrupt-Torvik-minutes rows.
Outside the envelope the API returns NULL and the UI shows "—" — junk is
hidden, never clipped into a fake value.

Surfaces: PlayerDetail shows the split inline in the CamPom header chip;
the Players grid carries sortable CPO / CPD columns; the TeamDetail
roster shows the split in the CamPom cell tooltip.

---

## Validation — how well does CamPom identify the best players?

*(Study run 2026-07-31 over all 12 ingested seasons, 2015–2026.)*

CamPom is a **descriptive grade**: its job is that the best player in the
country carries the highest score, not that a roster's scores reconcile to
team results. Everything below is measured against that goal.

### Ground truth

All-America selections and AP Player of the Year, 2015–2026 — **193 rows over
12 seasons, all 193 resolved to a `torvik_pid`**. That is the 125 official
consensus first/second-team selections plus a 68-player **derived** third
team. The data lives at `data/awards/consensus_all_americans.csv`, is
regenerated by `training/build_awards_data.py`, and is loaded and scored with
`training/awards.py` (`load_awards()` / `score_metric()`), which owns the name
normalization, school disambiguation, and the `PID_OVERRIDES` table. Those
overrides no longer exist because rows are *unreachable* — #243 fixed the
linkage — but because the award selectors use a player's common name where
NatStat stores the legal one (Ja/Temetrius Morant, Obi/Obadiah Toppin). The
join could now go through `torvik_player_stats.player_name`, which carries
Torvik's common-name spelling; see the note on the table itself.

The NCAA recognizes only two consensus teams. The third tier extends the same
official point system (3/2/1 over AP, USBWA, NABC, Sporting News) one band
further. It is trustworthy because the builder's own gates require that the
*same* computation reproduce the officially published first and second teams
in all 12 seasons — which it does — before the third band is written. See
`data/awards/README.md`.

Scoring is NDCG@25 with tier weights (POY = 4, consensus 1st = 3, consensus
2nd = 2, derived 3rd = 1), plus plain recall of All-Americans into the top
10 / top 25. The qualified pool is GP ≥ 5 and `minutes_per_game` ≥ 10 — note
that this column actually stores *share of team minutes*, not MPG. That is a
column-naming misnomer rather than a live ingest bug (`total_minutes` holds
the true MPG and `compute_campom` reads the right column for each; the rename
is tracked as a #243 follow-up in ROADMAP), so the cut is more permissive than
it reads. It is applied identically to every metric compared, so the
comparison is unaffected.

### Headline result — CamPom clearly beats raw GBPM

| metric | raw `gbpm` | `cam_gbpm_v3_psos` | relative |
| --- | --- | --- | --- |
| NDCG@25 | 0.603 | **0.764** | **+27%** |
| All-Americans in top 10 | 0.274 | **0.442** | **+61%** |
| All-Americans in top 25 | 0.499 | **0.728** | +46% |
| POY ranked #1 | 0.583 | 0.583 | — |
| POY in top 5 | 0.750 | **0.917** | +22% |

Reproduce with `cd training && ./.venv/bin/python awards.py`. Recall figures
are lower than under a two-tier ground truth simply because 193 awardees
compete for the same top-10 and top-25 slots; NDCG@25 is the comparable
measure.

**Restated over 12 of 12 seasons (2026-08-01, issue #243).** These figures
were first published over **11** seasons: Obi Toppin's 2020 row had a NULL
`cam_gbpm_v3_psos` from the Torvik linkage bug and fell out of the qualified
pool entirely, taking the whole 2020 POY comparison with it. With that season
restored, **the POY@1 advantage disappears — raw GBPM ranks Toppin #1 in 2020
and CamPom ranks him 5th, so both metrics now sit at 7/12.** Everything else
holds or improves: NDCG@25 +0.16, top-10 recall +0.17, POY@5 +0.17. The
headline claim is unchanged and the ranking evidence is if anything cleaner,
but the specific "+17% on POY ranked #1" line from the original writeup was an
artifact of the excluded season and should not be cited.

The volume adjustment is what produces the gap. Raw GBPM crowns the
efficient low-usage role player — Gary Clark (20.8 usage) in 2018, Xavier
Tillman (21.6) in 2020. CamPom replaces them with Trae Young and Markus
Howard, and recovers Cooper Flagg (2025) and Cameron Boozer (2026) as
outright #1.

### Secondary strengths

| property | raw `gbpm` | CamPom | note |
| --- | --- | --- | --- |
| Year-over-year rank stability | 0.685 | **0.743** | returning players |
| NBA draft separation (AUC) | 0.908 | **0.921** | drafted vs undrafted |
| Transferable team value (R²) | 0.693 | **0.753** | prior-season roster → team AdjEM |

### Known weakness — do not use CamPom for team attribution

Aggregated over a roster to explain the **current** season's team quality,
CamPom is materially **worse** than raw GBPM (AdjEM R² 0.960 vs 0.977;
win% R² 0.454 vs 0.645). This is by design, not a defect: the volume
multipliers deliberately break the per-100-possession additivity that makes
raw GBPM aggregate cleanly to team margin. CamPom trades descriptive
accuracy for portability. **For "why was this team good," use raw GBPM;
for "how good is this player," use CamPom.**

### Tuning — the constants are validated; leave them alone

An 864-config grid over all seven constants, selected leave-one-season-out,
**scores worse than the shipped values** (0.762 vs 0.777). Naive in-sample
tuning would have reported 0.797 and looked like a +0.02 win — it is
selection noise. LOSO pick stability confirms it: five different configs
win across twelve folds.

Single-knob paired tests (one constant moved, others at production, signed
over 12 seasons) — nothing clears "positive, ≥ 8/12 wins, p < 0.10":

| change | ΔNDCG | W-L | p |
| --- | --- | --- | --- |
| `CAMPOM_SOS_TRANSFER_RATE` 0.5 → 0.75 | +0.0082 | 8-3 | 0.175 |
| `CAMPOM_DEFENSE_DISCOUNT` 0.1 → 0.2 | +0.0080 | 7-4 | 0.147 |
| `CAMPOM_PLAYER_SOS_TRANSFER_RATE` 0.15 → 0.30 | +0.0074 | 6-6 | 0.569 |
| **`CAMPOM_MINUTES_EXPONENT` 0.5 → 0.35** | **−0.0107** | **3-9** | **0.077** |
| `CAMPOM_SOS_TRANSFER_RATE` 0.5 → 0.25 | −0.0061 | 2-9 | 0.147 |
| `CAMPOM_PLAYER_SOS_TRANSFER_RATE` 0.15 → 0.05 | −0.0080 | 4-8 | 0.301 |

The most consistent finding in the study is that **weakening** any
adjustment hurts. Every hand-picked constant is defended from below and
none can be improved from above. Two leads sit at p ≈ 0.15 (conference SOS
up to 0.75, defense discount up to 0.2) — re-test as seasons accumulate,
but neither justifies a change today.

### Rejected extensions

Each was tested and did not survive:

- **Un-freezing `USG_REF`** to a per-season mean: −0.005, wins 1/12. The
  frozen reference is empirically better despite looking inconsistent.
- **`stops`** as an added term: flat-to-worse at every weight (0.796 →
  0.791–0.795), despite helping on draft and team-attribution targets.
- **Box / shot profile, height, `class_year`**: help only on NBA-draft
  targets. `class_year` is the single largest apparent "gain" (+0.041 AUC)
  and is pure draft-eligibility bias — freshmen are drafted at 5.20% vs
  seniors at 1.42% at equal production. Height contributes exactly zero to
  team attribution. Both are NBA-scouting artifacts, not college value.
- **RAPM / on-off inputs**: +0.002. Consistent with the RAPM verdict in
  `docs/rapm_methodology.md`.
- **A rate/value restructure** (splitting the signed rate from volume so
  roster values sum to team AdjEM): failed its acceptance gate and produced
  a 9/10 identical transfer leaderboard.
- **A free-form model over CamPom's own inputs**: 0.928 vs the formula's
  0.921 on draft AUC, and *worse* on value discovery — the hand-written
  formula is already at the ceiling of the information its inputs carry.

**Do not tune against NBA draft outcome or team attribution.** They pull in
opposite directions and neither is what CamPom is for: draft rewards being
young and tall, team attribution rewards the winningest role player. The
same constant grid produces opposite recommendations depending on which is
used. Awards are the anchor.
