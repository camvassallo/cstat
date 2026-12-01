//! Curated list of games the feed publishes that should not be on the site.
//!
//! NatStat occasionally lists a game that is not part of a team's season, such
//! as Christian Brothers at Memphis on 2026-11-05. Nothing in the payload marks
//! one: its shape matches a real game against a non-D1 opponent, and those stay,
//! because they count toward the displayed W-L. Being missing from ESPN does not
//! separate them either, since real non-D1 games are missing there too. So the
//! list is by hand.
//!
//! An entry is keyed on the NatStat game id, the ESPN event id, or both. The
//! NatStat key covers NatStat's feed (`parse_game` in `cstat-ingest` refuses
//! these ids). The ESPN key covers the sources that are not NatStat: the CBBD
//! gap-fill and schedule refresh never create a game on a listed event. The
//! stored row is deleted by either key, by NatStat's schedule refresh and by
//! the CBBD one alike, so an exclusion takes effect without NatStat
//! (docs/natstat_migration_plan.md, #521).
//!
//! The file is `include_str!`-compiled, like `data/player_display_names.json`,
//! so **editing it needs a redeploy, not a data sync**.

use serde::Deserialize;
use std::collections::HashSet;
use std::sync::OnceLock;

const EXCLUDED_GAMES_JSON: &str = include_str!("../../../data/excluded_games.json");

#[derive(Debug, Deserialize)]
struct ExcludedGames {
    games: Vec<ExcludedGame>,
}

/// `game` and `reason` are for the person reading the file. Only the ids are
/// used; an entry needs at least one.
#[derive(Debug, Deserialize)]
struct ExcludedGame {
    #[serde(default)]
    natstat_id: Option<String>,
    #[serde(default)]
    espn_id: Option<String>,
}

struct Ids {
    natstat: HashSet<String>,
    espn: HashSet<String>,
}

fn ids() -> &'static Ids {
    static IDS: OnceLock<Ids> = OnceLock::new();
    IDS.get_or_init(|| {
        let games = serde_json::from_str::<ExcludedGames>(EXCLUDED_GAMES_JSON)
            .expect("data/excluded_games.json is compiled in and must parse")
            .games;
        assert!(
            games
                .iter()
                .all(|g| g.natstat_id.is_some() || g.espn_id.is_some()),
            "every data/excluded_games.json entry needs a natstat_id or an espn_id"
        );
        Ids {
            natstat: games.iter().filter_map(|g| g.natstat_id.clone()).collect(),
            espn: games.iter().filter_map(|g| g.espn_id.clone()).collect(),
        }
    })
}

/// Whether this NatStat game id is on the exclusion list.
pub fn is_excluded(natstat_id: &str) -> bool {
    ids().natstat.contains(natstat_id)
}

/// Whether this ESPN event id is on the exclusion list.
pub fn is_excluded_espn(espn_id: &str) -> bool {
    ids().espn.contains(espn_id)
}

/// Every excluded NatStat game id, sorted.
pub fn excluded_game_ids() -> Vec<String> {
    let mut all: Vec<String> = ids().natstat.iter().cloned().collect();
    all.sort();
    all
}

/// Every excluded ESPN event id, sorted.
pub fn excluded_espn_ids() -> Vec<String> {
    let mut all: Vec<String> = ids().espn.iter().cloned().collect();
    all.sort();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_parses_and_matches_exact_ids() {
        assert!(is_excluded("1517094"));
        assert!(!is_excluded("151709"));
        assert!(excluded_game_ids().contains(&"1517094".to_string()));
    }

    #[test]
    fn espn_keys_are_read_and_kept_apart_from_natstat_keys() {
        // Every listed ESPN id is found, and a NatStat id is not mistaken for
        // one (the two id spaces look alike).
        for id in excluded_espn_ids() {
            assert!(is_excluded_espn(&id));
        }
        assert!(!is_excluded_espn("1517094"));
    }
}
