//! Pooled RAPM, the fit behind the "Adj on/off (RAPM)" line on player pages.
//!
//! A port of `training/rapm.py`'s default (pooled) mode, so the nightly can
//! refit the season being played on prod instead of waiting for a laptop
//! (docs/tipoff_self_sufficiency_plan.md B6). Methodology and the evidence for
//! every constant: docs/rapm_methodology.md §4, §8 and §10.7. **This module
//! must produce the same coefficients as `rapm.py`**; the fixture test below
//! pins it to values sklearn produced, and `rapm.py --single` remains the only
//! way to run the one-season comparison fit.
//!
//! For a target season S the window is S and the two seasons before it that
//! have games, skipping 2019 (no paired stints). Each observation is one
//! (team, lineup, opponent lineup, home offense) over a season with
//!
//! ```text
//! y = 100 * points_for / possessions_for
//! w = possessions_for * 0.7^(S - season)
//! ```
//!
//! regressed on a +1 per offensive player (O block), +1 per defending player
//! (D block) and a home-offense indicator, by ridge with an unpenalized
//! intercept at lambda 2000. Columns are careers, not player-seasons: player
//! ids are chained across the window on `natstat_id` OR `torvik_pid`
//! (union-find), and a player with neither stays his own career. Net RAPM is
//! O minus D, because a positive D coefficient means the opponent scores more
//! with him on the floor.
//!
//! The ridge is solved by preconditioned conjugate gradient on the centered
//! normal equations, matrix-free, to a far tighter tolerance than sklearn's
//! default, so the two agree to sklearn's tolerance.
//!
//! Seasons come from `lineup_stints` when it has paired stints for them and
//! from `rapm_stint_history` (migration 082) otherwise; prod holds only the
//! seasons it has ingested play-by-play for. A window season found in neither
//! fails the fit rather than fitting a shorter window, which would be the
//! measurably worse single-season number under the same column header.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

pub const POOLED_WINDOW: usize = 3;
pub const POOLED_DECAY: f64 = 0.7;
pub const POOLED_LAMBDA: f64 = 2000.0;
pub const POOLED_PRIOR: &str = "pooled_w3_d0.7";
/// Seasons with no usable paired stints; never part of a window.
pub const CORRUPT_SEASONS: &[i32] = &[2019];
const FIRST_SEASON: i32 = 2015;

/// Stint sources whose rows pair both lineups. NatStat's per-game `natstat`
/// units have no opponent lineup and are never observations.
const PAIRED_FILTER: &str = "ls.source IN ('replay', 'onfloor', 'replay_shadow')
       AND array_length(ls.lineup, 1) = 5
       AND array_length(ls.opp_lineup, 1) = 5
       AND ls.possessions_for > 0";

const CG_TOLERANCE: f64 = 1e-10;
const CG_MAX_ITERATIONS: usize = 20_000;

#[derive(Debug, thiserror::Error)]
pub enum RapmError {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(
        "season {season} is in the {target} RAPM window but has no paired stints in \
         lineup_stints or rapm_stint_history; load it with `cstat-ingest rapm \
         --build-history` on a database that has its play-by-play and push \
         rapm_stint_history"
    )]
    MissingWindowSeason { target: i32, season: i32 },
    #[error(
        "rapm_stint_history {season} names {missing} player ids this database's `players` \
         has no {season} row for; it was built on a database whose ids do not match. \
         Rebuild it where the ids match and push it again"
    )]
    UnknownHistoryPlayers { season: i32, missing: usize },
    #[error(
        "season {season} has no paired stints in lineup_stints; refusing to clear its \
         rapm_stint_history rows. Run --build-history on the database that has its \
         play-by-play"
    )]
    NoStintsToBuild { season: i32 },
    #[error(
        "RAPM solve did not converge: relative residual {residual:e} after {iterations} iterations"
    )]
    NoConvergence { residual: f64, iterations: usize },
}

/// One observation: a lineup's offense against one opposing lineup over a
/// season, summed.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub season: i32,
    pub lineup: [Uuid; 5],
    pub opp_lineup: [Uuid; 5],
    pub home_offense: bool,
    pub points_for: f64,
    pub possessions_for: f64,
    pub stints: i64,
}

/// A career's fitted effects and identification sample.
#[derive(Debug, Clone, PartialEq)]
pub struct CareerEffect {
    pub o: f64,
    pub d: f64,
    /// Possessions on the floor across the window, undecayed: the display
    /// floor reads this as how much evidence backs the number.
    pub possessions: f64,
    pub stints: i64,
}

#[derive(Debug)]
pub struct WindowFit {
    pub intercept: f64,
    pub home: f64,
    pub iterations: usize,
    /// Keyed by career id (the union-find root, itself a player id).
    pub effects: HashMap<Uuid, CareerEffect>,
}

/// The window ending at `target`: up to [`POOLED_WINDOW`] seasons from
/// `seasons`, newest first walking back, skipping [`CORRUPT_SEASONS`].
/// Returned oldest first, as `rapm.py`'s `window_seasons`.
pub fn window_seasons(target: i32, seasons: &HashSet<i32>) -> Vec<i32> {
    let mut out = Vec::new();
    let mut s = target;
    while out.len() < POOLED_WINDOW && s >= FIRST_SEASON {
        if !CORRUPT_SEASONS.contains(&s) && seasons.contains(&s) {
            out.push(s);
        }
        s -= 1;
    }
    out.reverse();
    out
}

/// Union-find over player-season ids, joining any two that share a
/// `natstat_id` or a `torvik_pid`. Returns each id's career root.
pub fn career_map(keys: &[(Uuid, Option<String>, Option<i32>)]) -> HashMap<Uuid, Uuid> {
    fn find(parent: &mut HashMap<Uuid, Uuid>, x: Uuid) -> Uuid {
        let mut root = x;
        while let Some(&p) = parent.get(&root) {
            if p == root {
                break;
            }
            root = p;
        }
        // Path compression.
        let mut cur = x;
        while cur != root {
            let next = parent[&cur];
            parent.insert(cur, root);
            cur = next;
        }
        root
    }

    let mut parent: HashMap<Uuid, Uuid> = HashMap::new();
    for (id, _, _) in keys {
        parent.entry(*id).or_insert(*id);
    }
    let mut by_natstat: BTreeMap<&str, Vec<Uuid>> = BTreeMap::new();
    let mut by_torvik: BTreeMap<i32, Vec<Uuid>> = BTreeMap::new();
    for (id, natstat, torvik) in keys {
        if let Some(n) = natstat {
            by_natstat.entry(n.as_str()).or_default().push(*id);
        }
        if let Some(t) = torvik {
            by_torvik.entry(*t).or_default().push(*id);
        }
    }
    let groups = by_natstat.values().chain(by_torvik.values());
    for ids in groups {
        for other in &ids[1..] {
            let a = find(&mut parent, ids[0]);
            let b = find(&mut parent, *other);
            if a != b {
                parent.insert(b, a);
            }
        }
    }
    let ids: Vec<Uuid> = parent.keys().copied().collect();
    ids.into_iter()
        .map(|id| (id, find(&mut parent, id)))
        .collect()
}

/// Fit the decayed window. `observations` may span any seasons; the newest
/// one present is weighted 1.
pub fn fit_window(
    observations: &[Observation],
    careers: &HashMap<Uuid, Uuid>,
    decay: f64,
    lambda: f64,
) -> Result<WindowFit, RapmError> {
    let career_of = |p: &Uuid| *careers.get(p).unwrap_or(p);
    let newest = observations.iter().map(|o| o.season).max().unwrap_or(0);

    let mut ids: Vec<Uuid> = observations
        .iter()
        .flat_map(|o| o.lineup.iter().chain(o.opp_lineup.iter()))
        .map(career_of)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    ids.sort();
    let index: HashMap<Uuid, usize> = ids.iter().enumerate().map(|(i, c)| (*c, i)).collect();
    let n = ids.len();
    let p = 2 * n + 1;

    // Design rows: 10 player columns plus the home column when set.
    let mut cols: Vec<Vec<usize>> = Vec::with_capacity(observations.len());
    let mut w: Vec<f64> = Vec::with_capacity(observations.len());
    let mut y: Vec<f64> = Vec::with_capacity(observations.len());
    for o in observations {
        let mut row = Vec::with_capacity(11);
        row.extend(o.lineup.iter().map(|q| index[&career_of(q)]));
        row.extend(o.opp_lineup.iter().map(|q| n + index[&career_of(q)]));
        if o.home_offense {
            row.push(2 * n);
        }
        cols.push(row);
        w.push(o.possessions_for * decay.powi(newest - o.season));
        y.push(100.0 * o.points_for / o.possessions_for);
    }

    let w_sum: f64 = w.iter().sum();
    let mut x_off = vec![0.0; p];
    let mut y_off = 0.0;
    for ((row, wi), yi) in cols.iter().zip(&w).zip(&y) {
        for &j in row {
            x_off[j] += wi;
        }
        y_off += wi * yi;
    }
    for v in &mut x_off {
        *v /= w_sum;
    }
    y_off /= w_sum;

    // A v = Xc' W Xc v + lambda v, with Xc = X - 1 x_off'.
    let apply = |v: &[f64], out: &mut [f64]| {
        let shift: f64 = x_off.iter().zip(v).map(|(a, b)| a * b).sum();
        out.iter_mut().for_each(|o| *o = 0.0);
        let mut u_sum = 0.0;
        for (row, wi) in cols.iter().zip(&w) {
            let t: f64 = row.iter().map(|&j| v[j]).sum::<f64>() - shift;
            let u = wi * t;
            u_sum += u;
            for &j in row {
                out[j] += u;
            }
        }
        for j in 0..p {
            out[j] += -x_off[j] * u_sum + lambda * v[j];
        }
    };

    // b = Xc' W (y - y_off)
    let mut rhs = vec![0.0; p];
    let mut u_sum = 0.0;
    for ((row, wi), yi) in cols.iter().zip(&w).zip(&y) {
        let u = wi * (yi - y_off);
        u_sum += u;
        for &j in row {
            rhs[j] += u;
        }
    }
    for j in 0..p {
        rhs[j] -= x_off[j] * u_sum;
    }

    // Jacobi preconditioner: diag(A)_j = W m_j (1 - m_j) + lambda for a
    // 0/1 column with weighted mean m_j.
    let inv_diag: Vec<f64> = x_off
        .iter()
        .map(|m| 1.0 / (w_sum * m * (1.0 - m) + lambda))
        .collect();

    let (coef, iterations) = conjugate_gradient(apply, &rhs, &inv_diag)?;
    let intercept = y_off - x_off.iter().zip(&coef).map(|(a, b)| a * b).sum::<f64>();

    let mut possessions = vec![0.0; n];
    let mut stints = vec![0i64; n];
    for (o, row) in observations.iter().zip(&cols) {
        for &j in &row[..10] {
            let c = if j < n { j } else { j - n };
            possessions[c] += o.possessions_for;
            stints[c] += o.stints;
        }
    }
    let effects = ids
        .iter()
        .enumerate()
        .map(|(i, c)| {
            (
                *c,
                CareerEffect {
                    o: coef[i],
                    d: coef[n + i],
                    possessions: possessions[i],
                    stints: stints[i],
                },
            )
        })
        .collect();
    Ok(WindowFit {
        intercept,
        home: coef[2 * n],
        iterations,
        effects,
    })
}

fn conjugate_gradient(
    apply: impl Fn(&[f64], &mut [f64]),
    rhs: &[f64],
    inv_diag: &[f64],
) -> Result<(Vec<f64>, usize), RapmError> {
    let p = rhs.len();
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
    let rhs_norm = dot(rhs, rhs).sqrt();
    let mut x = vec![0.0; p];
    if rhs_norm == 0.0 {
        return Ok((x, 0));
    }
    let mut r = rhs.to_vec();
    let mut z: Vec<f64> = r.iter().zip(inv_diag).map(|(a, b)| a * b).collect();
    let mut d = z.clone();
    let mut rz = dot(&r, &z);
    let mut ad = vec![0.0; p];
    for it in 1..=CG_MAX_ITERATIONS {
        apply(&d, &mut ad);
        let alpha = rz / dot(&d, &ad);
        for j in 0..p {
            x[j] += alpha * d[j];
            r[j] -= alpha * ad[j];
        }
        let residual = dot(&r, &r).sqrt() / rhs_norm;
        if residual < CG_TOLERANCE {
            return Ok((x, it));
        }
        for j in 0..p {
            z[j] = r[j] * inv_diag[j];
        }
        let rz_next = dot(&r, &z);
        let beta = rz_next / rz;
        rz = rz_next;
        for j in 0..p {
            d[j] = z[j] + beta * d[j];
        }
    }
    Err(RapmError::NoConvergence {
        residual: dot(&r, &r).sqrt() / rhs_norm,
        iterations: CG_MAX_ITERATIONS,
    })
}

/// (team, lineup, opponent lineup, home offense, points, possessions, stints)
type ObsRow = (Uuid, Vec<Uuid>, Vec<Uuid>, bool, f64, f64, i64);
/// (team, lineup, opponent lineup, home offense)
type ObsKey = (Uuid, [Uuid; 5], [Uuid; 5], bool);

/// Merge rows into one observation per (team, lineup, opponent, home), with
/// both lineups sorted. The team rides along in the key, as in the history
/// table, but is not a regressor.
fn to_observations(season: i32, rows: Vec<ObsRow>) -> Vec<Observation> {
    let mut merged: BTreeMap<ObsKey, (f64, f64, i64)> = BTreeMap::new();
    for (team, lineup, opp, home, pts, poss, stints) in rows {
        let (Ok(mut l), Ok(mut o)) = (
            <[Uuid; 5]>::try_from(lineup.as_slice()),
            <[Uuid; 5]>::try_from(opp.as_slice()),
        ) else {
            continue;
        };
        l.sort();
        o.sort();
        let e = merged.entry((team, l, o, home)).or_insert((0.0, 0.0, 0));
        e.0 += pts;
        e.1 += poss;
        e.2 += stints;
    }
    merged
        .into_iter()
        .filter(|(_, (_, poss, _))| *poss > 0.0)
        .map(
            |((_, lineup, opp_lineup, home_offense), (pts, poss, stints))| Observation {
                season,
                lineup,
                opp_lineup,
                home_offense,
                points_for: pts,
                possessions_for: poss,
                stints,
            },
        )
        .collect()
}

async fn stints_rows(pool: &PgPool, season: i32) -> Result<Vec<ObsRow>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT ls.team_id, ls.lineup, ls.opp_lineup,
                (ls.team_id = g.home_team_id AND NOT g.is_neutral_site) AS home_offense,
                SUM(ls.points_for)::float8, SUM(ls.possessions_for)::float8, COUNT(*)::int8
           FROM lineup_stints ls
           JOIN games g ON g.id = ls.game_id
          WHERE ls.season = $1 AND {PAIRED_FILTER}
          GROUP BY 1, 2, 3, 4"
    ))
    .bind(season)
    .fetch_all(pool)
    .await
}

async fn has_stints(pool: &PgPool, season: i32) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM lineup_stints ls WHERE ls.season = $1 AND {PAIRED_FILTER})"
    ))
    .bind(season)
    .fetch_one(pool)
    .await
}

/// Where a window season's observations come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeasonSource {
    Stints,
    History,
}

impl fmt::Display for SeasonSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SeasonSource::Stints => "lineup_stints",
            SeasonSource::History => "rapm_stint_history",
        })
    }
}

/// The target season always comes from `lineup_stints`, which the nightly
/// has just rebuilt. An earlier window season comes from `rapm_stint_history`
/// when it has rows for it: that table holds the whole season by
/// construction, while stints for a past season on prod could be a fragment
/// (one hand-run date), which would otherwise replace the full season quietly.
/// Without history rows, an earlier season falls back to its stints, which is
/// the laptop's case for every season but the two the table carries.
async fn load_season(
    pool: &PgPool,
    target: i32,
    season: i32,
) -> Result<(SeasonSource, Vec<Observation>), RapmError> {
    let history = if season == target {
        Vec::new()
    } else {
        history_rows(pool, season).await?
    };
    if history.is_empty() {
        if has_stints(pool, season).await? {
            let rows = stints_rows(pool, season).await?;
            return Ok((SeasonSource::Stints, to_observations(season, rows)));
        }
        return Err(RapmError::MissingWindowSeason { target, season });
    }
    Ok((SeasonSource::History, to_observations(season, history)))
}

async fn history_rows(pool: &PgPool, season: i32) -> Result<Vec<ObsRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT team_id, lineup, opp_lineup, home_offense, points_for, possessions_for,
                stints::int8
           FROM rapm_stint_history WHERE season = $1",
    )
    .bind(season)
    .fetch_all(pool)
    .await
}

#[derive(Debug, Clone, PartialEq)]
pub struct RapmRow {
    pub player_id: Uuid,
    pub o_rapm: f64,
    pub d_rapm: f64,
    pub net_rapm: f64,
    pub paired_possessions: f64,
    pub stint_count: i64,
}

#[derive(Debug)]
pub struct RapmReport {
    pub season: i32,
    /// Each window season and where it was read from; empty when the target
    /// season has no paired stints yet or is in no window, and nothing was fitted.
    pub window: Vec<(i32, SeasonSource, usize)>,
    pub careers: usize,
    pub intercept: f64,
    pub home: f64,
    pub iterations: usize,
    pub rows: Vec<RapmRow>,
    pub written: bool,
}

impl fmt::Display for RapmReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.window.is_empty() {
            return write!(
                f,
                "RAPM {}: nothing fitted (no paired stints yet, or a season no window includes)",
                self.season
            );
        }
        let window: Vec<String> = self
            .window
            .iter()
            .map(|(s, src, n)| format!("{s} ({n} obs from {src})"))
            .collect();
        write!(
            f,
            "RAPM {}: window [{}], {} careers, intercept {:.2}, home {:+.2}, {} CG iterations, \
             {} player rows{}",
            self.season,
            window.join(", "),
            self.careers,
            self.intercept,
            self.home,
            self.iterations,
            self.rows.len(),
            if self.written {
                " written"
            } else {
                " (dry run)"
            }
        )
    }
}

/// Fit the pooled window ending at `season` and, unless `dry_run`, replace
/// that season's `player_rapm` rows. Other seasons are never touched.
pub async fn refresh_season(
    pool: &PgPool,
    season: i32,
    dry_run: bool,
) -> Result<RapmReport, RapmError> {
    let mut report = RapmReport {
        season,
        window: Vec::new(),
        careers: 0,
        intercept: 0.0,
        home: 0.0,
        iterations: 0,
        rows: Vec::new(),
        written: false,
    };
    if !has_stints(pool, season).await? {
        info!("{report}");
        return Ok(report);
    }

    let game_seasons: Vec<i32> = sqlx::query_scalar("SELECT DISTINCT season FROM games")
        .fetch_all(pool)
        .await?;
    let window = window_seasons(season, &game_seasons.into_iter().collect());
    if !window.contains(&season) {
        // A CORRUPT_SEASONS year has stints (the lineups capture) but is in
        // no window, its own included. Fitting would find none of its players
        // and the write would clear the season, so do nothing, as rapm.py does.
        info!("{report}");
        return Ok(report);
    }

    let mut observations = Vec::new();
    let mut target_players: HashSet<Uuid> = HashSet::new();
    for &s in &window {
        let (source, obs) = load_season(pool, season, s).await?;
        if s == season {
            for o in &obs {
                target_players.extend(o.lineup.iter().chain(o.opp_lineup.iter()));
            }
        }
        report.window.push((s, source, obs.len()));
        observations.extend(obs);
    }

    // Career keys, one row per (player, Torvik profile). The fan-out the
    // torvik_join_shape guard exists for is wanted here: a player with two
    // profiles has two keys, and both should chain. Nothing is summed over
    // these rows, and it is the row set `rapm.py`'s KEYS_QUERY reads.
    let keys: Vec<(Uuid, Option<String>, Option<i32>)> = sqlx::query_as(
        "SELECT p.id, p.natstat_id, tps.torvik_pid
           FROM players p
           LEFT JOIN torvik_player_stats tps  -- ALLOW_TORVIK_PLAYER_ID_JOIN: key collection, see above
                  ON tps.player_id = p.id AND tps.season = p.season
          WHERE p.season = ANY($1)",
    )
    .bind(&window)
    .fetch_all(pool)
    .await?;
    let careers = career_map(&keys);

    // Player ids are minted per database. History rows pushed from a database
    // whose ids differ from this one's would still fit, but those players would
    // never chain to their current career, and their numbers would quietly lose
    // the pooling. Nothing else checks it: the push's id check covers `uuid`
    // columns, not the lineup arrays.
    for (s, source, _) in &report.window {
        if *source != SeasonSource::History {
            continue;
        }
        let missing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM (
                 SELECT DISTINCT unnest(lineup || opp_lineup) AS id
                   FROM rapm_stint_history WHERE season = $1
             ) h
             WHERE NOT EXISTS (SELECT 1 FROM players p WHERE p.id = h.id AND p.season = $1)",
        )
        .bind(s)
        .fetch_one(pool)
        .await?;
        if missing > 0 {
            return Err(RapmError::UnknownHistoryPlayers {
                season: *s,
                missing: missing as usize,
            });
        }
    }

    let fit = fit_window(&observations, &careers, POOLED_DECAY, POOLED_LAMBDA)?;
    report.careers = fit.effects.len();
    report.intercept = fit.intercept;
    report.home = fit.home;
    report.iterations = fit.iterations;

    let mut players: Vec<Uuid> = target_players.into_iter().collect();
    players.sort();
    report.rows = players
        .into_iter()
        .filter_map(|pid| {
            let e = fit.effects.get(careers.get(&pid).unwrap_or(&pid))?;
            Some(RapmRow {
                player_id: pid,
                o_rapm: e.o,
                d_rapm: e.d,
                net_rapm: e.o - e.d,
                paired_possessions: e.possessions,
                stint_count: e.stints,
            })
        })
        .collect();

    if !dry_run {
        write_season(pool, season, &report.rows).await?;
        report.written = true;
    }
    info!("{report}");
    Ok(report)
}

async fn write_season(pool: &PgPool, season: i32, rows: &[RapmRow]) -> Result<(), sqlx::Error> {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.player_id).collect();
    let o: Vec<f64> = rows.iter().map(|r| r.o_rapm).collect();
    let d: Vec<f64> = rows.iter().map(|r| r.d_rapm).collect();
    let net: Vec<f64> = rows.iter().map(|r| r.net_rapm).collect();
    let poss: Vec<f64> = rows.iter().map(|r| r.paired_possessions).collect();
    let stints: Vec<i32> = rows
        .iter()
        .map(|r| i32::try_from(r.stint_count).unwrap_or(i32::MAX))
        .collect();

    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM player_rapm WHERE season = $1")
        .bind(season)
        .execute(&mut *tx)
        .await?;
    // Team is the player's box-score team, as `rapm.py` and `player_on_off`.
    // `fitted_at` is naive UTC, as `rapm.py` writes it.
    sqlx::query(
        "INSERT INTO player_rapm (season, player_id, team_id, o_rapm, d_rapm, net_rapm,
                                  paired_possessions, stint_count, lambda, prior, fitted_at)
         SELECT $1, u.player_id, p.team_id, u.o, u.d, u.net, u.poss, u.stints, $8, $9,
                now() AT TIME ZONE 'utc'
           FROM UNNEST($2::uuid[], $3::float8[], $4::float8[], $5::float8[],
                       $6::float8[], $7::int4[])
                AS u(player_id, o, d, net, poss, stints)
           LEFT JOIN players p ON p.id = u.player_id",
    )
    .bind(season)
    .bind(&ids)
    .bind(&o)
    .bind(&d)
    .bind(&net)
    .bind(&poss)
    .bind(&stints)
    .bind(POOLED_LAMBDA)
    .bind(POOLED_PRIOR)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Rebuild `rapm_stint_history` for `seasons` from this database's
/// `lineup_stints`. Run where the play-by-play lives (the laptop), then push
/// the table. A season with no paired stints here is refused before anything
/// is deleted: on prod, which holds no past play-by-play, a rebuild would
/// otherwise wipe the only copy and fail every nightly after it.
pub async fn build_history(pool: &PgPool, seasons: &[i32]) -> Result<Vec<(i32, u64)>, RapmError> {
    for &season in seasons {
        if !has_stints(pool, season).await? {
            return Err(RapmError::NoStintsToBuild { season });
        }
    }
    let mut out = Vec::new();
    for &season in seasons {
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM rapm_stint_history WHERE season = $1")
            .bind(season)
            .execute(&mut *tx)
            .await?;
        let written = sqlx::query(&format!(
            "INSERT INTO rapm_stint_history
                 (season, team_id, lineup, opp_lineup, home_offense, points_for,
                  possessions_for, stints)
             SELECT ls.season, ls.team_id,
                    ARRAY(SELECT x FROM unnest(ls.lineup) x ORDER BY x),
                    ARRAY(SELECT x FROM unnest(ls.opp_lineup) x ORDER BY x),
                    (ls.team_id = g.home_team_id AND NOT g.is_neutral_site),
                    SUM(ls.points_for)::float8, SUM(ls.possessions_for)::float8,
                    COUNT(*)::int4
               FROM lineup_stints ls
               JOIN games g ON g.id = ls.game_id
              WHERE ls.season = $1 AND {PAIRED_FILTER}
              GROUP BY 1, 2, 3, 4, 5"
        ))
        .bind(season)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        info!(season, rows = written, "rebuilt rapm_stint_history");
        out.push((season, written));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_skips_2019_and_missing_seasons() {
        let all: HashSet<i32> = (2015..=2027).collect();
        assert_eq!(window_seasons(2027, &all), vec![2025, 2026, 2027]);
        assert_eq!(window_seasons(2021, &all), vec![2018, 2020, 2021]);
        assert_eq!(window_seasons(2020, &all), vec![2017, 2018, 2020]);
        assert_eq!(window_seasons(2016, &all), vec![2015, 2016]);
        assert_eq!(window_seasons(2015, &all), vec![2015]);
    }

    #[test]
    fn careers_chain_on_either_key() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let d = Uuid::from_u128(4);
        // a-b share a natstat id, b-c a torvik pid; d stands alone.
        let keys = vec![
            (a, Some("n1".to_string()), None),
            (b, Some("n1".to_string()), Some(7)),
            (c, Some("n2".to_string()), Some(7)),
            (d, None, None),
        ];
        let m = career_map(&keys);
        assert_eq!(m[&a], m[&b]);
        assert_eq!(m[&b], m[&c]);
        assert_eq!(m[&d], d);
        assert_ne!(m[&a], m[&d]);
    }

    /// Fixture: 12 players on 2 teams over two seasons, deterministic
    /// pseudo-random lineups and scores. Expected values from
    /// `sklearn.linear_model.Ridge(alpha=50, solver="sparse_cg", tol=1e-12)`
    /// on the same design, built the way `training/rapm.py`'s `fit_window`
    /// builds it (generator in the test's own comment below).
    #[test]
    fn matches_sklearn_ridge() {
        let (obs, careers) = fixture();
        let fit = fit_window(&obs, &careers, 0.7, 50.0).unwrap();
        let pid = |i: u128| Uuid::from_u128(i);
        let c = |i: u128| *careers.get(&pid(i)).unwrap_or(&pid(i));
        for (i, o, d) in EXPECTED {
            let e = &fit.effects[&c(*i)];
            assert!((e.o - o).abs() < 1e-6, "player {i} O {} vs {o}", e.o);
            assert!((e.d - d).abs() < 1e-6, "player {i} D {} vs {d}", e.d);
        }
        assert!(
            (fit.intercept - EXPECTED_INTERCEPT).abs() < 1e-6,
            "{}",
            fit.intercept
        );
        assert!((fit.home - EXPECTED_HOME).abs() < 1e-6, "{}", fit.home);
    }

    /// Grouping repeated (lineup, opponent, home) rows into one observation
    /// with summed points and possessions leaves the fit unchanged. The
    /// history table and the stints loader both rely on it.
    #[test]
    fn grouping_observations_preserves_the_fit() {
        let (obs, careers) = fixture();
        let raw = fit_window(&obs, &careers, 0.7, 50.0).unwrap();
        let mut grouped = Vec::new();
        for season in [2025, 2026] {
            let rows: Vec<ObsRow> = obs
                .iter()
                .filter(|o| o.season == season)
                .map(|o| {
                    (
                        Uuid::nil(),
                        o.lineup.to_vec(),
                        o.opp_lineup.to_vec(),
                        o.home_offense,
                        o.points_for,
                        o.possessions_for,
                        o.stints,
                    )
                })
                .collect();
            grouped.extend(to_observations(season, rows));
        }
        assert!(grouped.len() < obs.len(), "fixture should repeat matchups");
        let merged = fit_window(&grouped, &careers, 0.7, 50.0).unwrap();
        for (c, e) in &raw.effects {
            let m = &merged.effects[c];
            assert!((e.o - m.o).abs() < 1e-8 && (e.d - m.d).abs() < 1e-8);
            assert_eq!(e.stints, m.stints);
            assert!((e.possessions - m.possessions).abs() < 1e-9);
        }
        assert!((raw.intercept - merged.intercept).abs() < 1e-8);
    }

    // Generator (mirrored in training/test_rapm_parity.py, which produced the
    // constants): xorshift64 seeded 0x9E3779B97F4A7C15; for k in 0..400, the
    // season is 2025 + (k % 2), team A is players 1..=6 and team B 7..=12
    // (player 13 is player 1's next-season id, chained by natstat id), each
    // lineup drops one player chosen by the generator, home_offense = k % 3 == 0,
    // possessions = 1 + (r % 6), points = r % (2 * possessions + 2) with the
    // offense alternating teams by k.
    fn fixture() -> (Vec<Observation>, HashMap<Uuid, Uuid>) {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pid = |i: u128| Uuid::from_u128(i);
        let mut obs = Vec::new();
        for k in 0..400u64 {
            let season = 2025 + (k % 2) as i32;
            let team_a: Vec<u128> = if season == 2026 {
                vec![13, 2, 3, 4, 5, 6]
            } else {
                vec![1, 2, 3, 4, 5, 6]
            };
            let team_b: Vec<u128> = (7..=12).collect();
            let drop_a = (next() % 6) as usize;
            let drop_b = (next() % 6) as usize;
            let la: Vec<u128> = team_a
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != drop_a)
                .map(|(_, p)| *p)
                .collect();
            let lb: Vec<u128> = team_b
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != drop_b)
                .map(|(_, p)| *p)
                .collect();
            let (off, def) = if k % 4 < 2 { (la, lb) } else { (lb, la) };
            let poss = 1 + next() % 6;
            let pts = next() % (2 * poss + 2);
            let mut lineup = [Uuid::nil(); 5];
            let mut opp = [Uuid::nil(); 5];
            for i in 0..5 {
                lineup[i] = pid(off[i]);
                opp[i] = pid(def[i]);
            }
            obs.push(Observation {
                season,
                lineup,
                opp_lineup: opp,
                home_offense: k % 3 == 0,
                points_for: pts as f64,
                possessions_for: poss as f64,
                stints: 1,
            });
        }
        let mut keys: Vec<(Uuid, Option<String>, Option<i32>)> = (1..=13u128)
            .map(|i| (pid(i), Some(format!("n{i}")), None))
            .collect();
        keys[12].1 = Some("n1".to_string());
        (obs, career_map(&keys))
    }

    const EXPECTED_INTERCEPT: f64 = 119.90876453022564;
    const EXPECTED_HOME: f64 = -7.920612946382471;
    const EXPECTED: &[(u128, f64, f64)] = &[
        (1, -8.91287859832271, -2.000349577665789),
        (2, -2.0424924435275673, 5.666842213383295),
        (3, 2.949197155963258, -12.466677308647927),
        (4, 9.646063057676777, -12.634077144990753),
        (5, -1.952506370870932, 5.0132313414590115),
        (6, -0.8711719444848289, 17.604819620028366),
        (7, 2.4927177804401994, 10.139970884423054),
        (8, -13.663663148782156, -6.126313732566436),
        (9, -0.4089885433765131, -13.227739840202137),
        (10, 18.02057160374051, 18.544324434140936),
        (11, -0.3452223452077386, 3.8145417589157637),
        (12, -4.911626203248153, -14.328572648277198),
    ];
}
