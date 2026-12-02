//! Pregame watchability score for the Schedule tab (issue #429).
//!
//! One number per game, 0–100, answering "is this worth watching?" before
//! tipoff. It rewards two things and needs both: **quality** (both teams are
//! good) and **competitiveness** (the result is in doubt). A coin flip between
//! two bad teams is not watchable, and neither is a top-five team against a
//! cupcake.
//!
//! **The scale is absolute, not normalized per slate.** The best game on a
//! thin Tuesday does not read 100 just because it tops the day: two top-ten
//! teams in a coin flip approach 100, and a night of mid-majors tops out in
//! the 30s or 40s. The number therefore says whether tonight is worth it, not
//! only which game is the least bad.
//!
//! Display-only and deliberately simple, so a tooltip can say what it means
//! in a sentence. Nothing reads it back; tune the constants by eye on real
//! slates.

/// Mean team rating (AdjEM, points per 100 possessions) at which the base
/// quality tier is 0.5. On the 2026 board the median team is about −3, the
/// 75th-percentile +10 and the 90th +23.
const QUALITY_MIDPOINT: f64 = 0.0;

/// Logistic width of the base tier. Wide, so the bottom and middle of the
/// board stay readable: two median teams score ~0.43 on it and two bottom-50
/// teams (≈ −15) ~0.20.
///
/// It was once 5 points around +15, which put two median teams at 0.03: on
/// the 2026 opening night the median game scored 1.8 and only four of 78
/// cleared 20, so the number separated the marquee games from the rest and
/// nothing within the rest.
const QUALITY_WIDTH: f64 = 11.0;

/// Mean rating at which the elite tier is 0.5: two teams around the top 20.
///
/// The base tier alone saturates. With it as the whole quality term, two
/// top-50 teams (mean +22) scored 0.83 and two top-five teams (+36) 0.95, so
/// a #33-v-#53 coin flip outscored #4 Duke at #3 Florida (a six-point line)
/// on 2026-12-01, and #31-v-#29 outscored #1 Illinois at #4 Duke on
/// 2026-11-17. The elite tier is what separates a good game from a marquee.
const ELITE_MIDPOINT: f64 = 24.0;

/// Logistic width of the elite tier. Narrow: it moves from ~0.1 at a mean of
/// +15 to ~0.9 at +33, and is flat elsewhere.
const ELITE_WIDTH: f64 = 4.0;

/// Share of the quality term carried by the elite tier.
const ELITE_SHARE: f64 = 0.4;

/// Exponent on the distance from a coin flip in the closeness term. Above 1
/// so closeness is flat near even and falls away toward a lock: a 70/30 game
/// keeps 89% of its quality, an 80/20 game 72%, a 96/4 game 19% and a
/// 99.5/0.5 game 2.5%.
///
/// The old form, `(1 - |2p - 1|)^0.5`, was steepest right at the coin flip,
/// charging a 70/30 game (a six-point home favourite) 24% of its quality,
/// as much as a large gap in team quality, when such a game is in doubt
/// until the last minutes.
const CLOSENESS_EXPONENT: f64 = 2.5;

fn logistic(x: f64, midpoint: f64, width: f64) -> f64 {
    1.0 / (1.0 + (-(x - midpoint) / width).exp())
}

/// Quality of a matchup in `[0, 1]` from the two teams' ratings: a wide base
/// tier that keeps the whole board readable, plus an elite tier that keeps
/// rising where the base tier has flattened out.
///
/// The plain mean, not a min-weighted one: a mismatch is already priced by
/// the closeness term, and counting it twice would bury good-vs-very-good
/// games that are genuinely worth a look.
pub fn quality(home_rating: f64, away_rating: f64) -> f64 {
    let mean = (home_rating + away_rating) / 2.0;
    (1.0 - ELITE_SHARE) * logistic(mean, QUALITY_MIDPOINT, QUALITY_WIDTH)
        + ELITE_SHARE * logistic(mean, ELITE_MIDPOINT, ELITE_WIDTH)
}

/// Competitiveness in `[0, 1]`: 1 at a coin flip, 0 at a certainty. Symmetric,
/// so it does not matter which side's probability is passed.
pub fn closeness(home_win_prob: f64) -> f64 {
    let lean = (2.0 * home_win_prob.clamp(0.0, 1.0) - 1.0).abs();
    (1.0 - lean.powf(CLOSENESS_EXPONENT)).max(0.0)
}

/// Watchability, 0–100, rounded to one decimal.
///
/// `home_win_prob` is the pregame probability, so a finished game keeps the
/// score it had before tipoff.
pub fn watchability(home_rating: f64, away_rating: f64, home_win_prob: f64) -> f64 {
    let score = 100.0 * quality(home_rating, away_rating) * closeness(home_win_prob);
    (score * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_elite_teams_in_a_coin_flip_approach_but_do_not_reach_100() {
        let w = watchability(33.0, 31.0, 0.52);
        assert!(w > 88.0 && w < 100.0, "got {w}");
    }

    #[test]
    fn the_scale_is_absolute_so_a_weak_slate_tops_out_low() {
        // Two median teams in a pure coin flip: worth a look, not a marquee.
        let median = watchability(-3.0, -3.0, 0.5);
        assert!(median > 25.0 && median < 40.0, "got {median}");
        // Two solid mid-majors, close game: the 40s, well short of two
        // elite teams.
        let w = watchability(10.0, 8.0, 0.55);
        assert!(w > 40.0 && w < 65.0, "got {w}");
        // Two bottom-50 teams, even a coin flip, stay low.
        assert!(watchability(-15.0, -15.0, 0.5) < 20.0);
    }

    #[test]
    fn a_close_mid_major_game_outranks_a_top_team_against_a_cupcake() {
        // The ordering the old constants inverted: McNeese-UAB (+5 v +5,
        // 60/40) scored 10.6 and Kansas-Fordham (+32 v 0, 96/4) 15.4.
        assert!(watchability(5.0, 5.0, 0.6) > watchability(32.0, 0.0, 0.96));
    }

    #[test]
    fn a_marquee_game_with_a_clear_favourite_outranks_a_good_coin_flip() {
        // 2026-12-01: #4 Duke at #3 Florida (+36 mean, Florida 71%) scored
        // 72.1 and #33 Ole Miss at #53 Virginia Tech (+22, 54%) 79.4.
        assert!(watchability(37.0, 35.6, 0.709) > watchability(23.0, 21.2, 0.538));
        // 2026-11-17: #1 Illinois at #4 Duke against #31 Auburn at #29 West
        // Virginia.
        assert!(watchability(40.0, 34.0, 0.63) > watchability(20.0, 20.0, 0.47));
        // But not at any price: a top-five team as a big favourite over a
        // good one stays below the good coin flip.
        assert!(watchability(36.0, 10.0, 0.93) < watchability(23.0, 21.2, 0.538));
    }

    #[test]
    fn a_blowout_is_unwatchable_whatever_the_quality() {
        assert!(watchability(35.0, -5.0, 0.995) < 10.0);
    }

    #[test]
    fn closeness_is_symmetric_and_bounded() {
        for p in [0.0, 0.1, 0.3, 0.5, 0.73, 0.99, 1.0] {
            let c = closeness(p);
            assert!((0.0..=1.0).contains(&c));
            assert!((c - closeness(1.0 - p)).abs() < 1e-12);
        }
        assert_eq!(closeness(0.5), 1.0);
        assert_eq!(closeness(1.0), 0.0);
        // Out-of-range input is clamped rather than producing a negative.
        assert_eq!(closeness(1.4), 0.0);
    }

    #[test]
    fn monotone_in_quality_and_in_closeness() {
        assert!(watchability(20.0, 20.0, 0.6) > watchability(15.0, 15.0, 0.6));
        assert!(watchability(20.0, 20.0, 0.55) > watchability(20.0, 20.0, 0.75));
        // Order of the teams does not matter to quality.
        assert_eq!(quality(30.0, 5.0), quality(5.0, 30.0));
    }
}
