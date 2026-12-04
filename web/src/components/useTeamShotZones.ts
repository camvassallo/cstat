import { useEffect, useState } from 'react';
import { fetchTeamShotZones, type TeamShotZones } from '../api/client';

export interface ShotZonesPair {
  offense: TeamShotZones | null;
  defense: TeamShotZones | null;
}

const EMPTY: ShotZonesPair = { offense: null, defense: null };

/// A team's ranked shot zones for one season, both sides of the ball, from
/// `GET /api/teams/{id}/shot-zones`. The ranks are within that season.
///
/// Each response is stored with the (team, season) it answers and returned
/// only while that is still the one asked for, so changing team shows the
/// empty state rather than the previous team's chart, without the
/// synchronous reset the `set-state-in-effect` lint forbids.
export function useTeamShotZones(
  teamId: string | null | undefined,
  season: number | undefined,
): ShotZonesPair {
  const key = teamId ? `${teamId}:${season ?? ''}` : null;
  const [state, setState] = useState<{ key: string; data: ShotZonesPair } | null>(
    null,
  );
  useEffect(() => {
    if (!teamId || !key) return;
    let cancelled = false;
    fetchTeamShotZones(teamId, season)
      .then(
        (r) =>
          !cancelled &&
          setState({ key, data: { offense: r.offense, defense: r.defense } }),
      )
      .catch(() => !cancelled && setState({ key, data: EMPTY }));
    return () => {
      cancelled = true;
    };
  }, [teamId, season, key]);
  return state && state.key === key ? state.data : EMPTY;
}
