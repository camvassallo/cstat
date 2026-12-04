// Shared shot-efficiency gradient used by per-player `ShotDietCourt`
// and team-aggregate `TeamShotDiet`. Lives in its own non-component
// file so the React refresh plugin doesn't trip on mixed component /
// non-component exports.

/// Saturated red → yellow → green gradient mapping a normalized
/// percentile (0..1) to a Tailwind-ish CSS color. Below 0.5 walks
/// red→yellow; above 0.5 walks yellow→green. Returns muted slate
/// for missing input so unscored zones don't shout.
export const efficiencyColor = (pctile: number | null | undefined) => {
  if (pctile == null) return '#4b5563';
  const p = Math.max(0, Math.min(1, pctile));
  if (p <= 0.5) {
    const t = p / 0.5;
    const r = Math.round(239 + (250 - 239) * t);
    const g = Math.round(68 + (204 - 68) * t);
    const b = Math.round(68 + (21 - 68) * t);
    return `rgb(${r},${g},${b})`;
  }
  const t = (p - 0.5) / 0.5;
  const r = Math.round(250 + (34 - 250) * t);
  const g = Math.round(204 + (211 - 204) * t);
  const b = Math.round(21 + (103 - 21) * t);
  return `rgb(${r},${g},${b})`;
};

/// The four zones the team shot charts draw: rim, mid-range, three, and the
/// free-throw semicircle.
export type ZoneKey = 'rim' | 'mid' | 'tp' | 'ft';

export const ZONE_LABELS: Record<ZoneKey, string> = {
  rim: 'Rim',
  mid: 'Mid',
  tp: '3PT',
  ft: 'FT',
};

/// One zone of a ranked team shot chart. `rate` is the zone's FG% (FT% for
/// the FT zone); `share` is its share of FGA, null for FT.
export interface RankedZone {
  made: number;
  att: number;
  rate: number | null;
  lgRate: number | null;
  share: number | null;
  lgShare: number | null;
  rank: number;
}

export interface RankedZones {
  zones: Record<ZoneKey, RankedZone>;
  /// Free-throw rate: FTA per FGA. It belongs with the shot mix, not on the
  /// court, so it is kept apart from the FT zone.
  ftRate: { value: number | null; lg: number | null; rank: number };
  nTeams: number;
  fga: number;
}

/// The fields shared by the offense and defense rows of
/// `GET /api/teams/{id}/shot-zones` (`TeamShotZones` in the API client).
/// Declared structurally so this file needs no API import.
interface ShotZonesRow {
  games: number;
  rim_made: number;
  rim_att: number;
  mid_made: number;
  mid_att: number;
  tp_made: number;
  tp_att: number;
  ft_made: number;
  ft_att: number;
  rim_rank: number;
  mid_rank: number;
  tp_rank: number;
  ft_rank: number;
  ft_rate_rank: number;
  n_teams: number;
  lg_rim_pct: number | null;
  lg_mid_pct: number | null;
  lg_tp_pct: number | null;
  lg_ft_pct: number | null;
  lg_ft_rate: number | null;
  lg_rim_share: number | null;
  lg_mid_share: number | null;
  lg_tp_share: number | null;
}

export function rankedZones(d: ShotZonesRow): RankedZones {
  const fga = d.rim_att + d.mid_att + d.tp_att;
  const ratio = (num: number, den: number) => (den > 0 ? num / den : null);
  const fg = (
    made: number,
    att: number,
    lgRate: number | null,
    lgShare: number | null,
    rank: number,
  ): RankedZone => ({
    made,
    att,
    rate: ratio(made, att),
    lgRate,
    share: ratio(att, fga),
    lgShare,
    rank,
  });
  return {
    zones: {
      rim: fg(d.rim_made, d.rim_att, d.lg_rim_pct, d.lg_rim_share, d.rim_rank),
      mid: fg(d.mid_made, d.mid_att, d.lg_mid_pct, d.lg_mid_share, d.mid_rank),
      tp: fg(d.tp_made, d.tp_att, d.lg_tp_pct, d.lg_tp_share, d.tp_rank),
      ft: {
        made: d.ft_made,
        att: d.ft_att,
        rate: ratio(d.ft_made, d.ft_att),
        lgRate: d.lg_ft_pct,
        share: null,
        lgShare: null,
        rank: d.ft_rank,
      },
    },
    ftRate: { value: ratio(d.ft_att, fga), lg: d.lg_ft_rate, rank: d.ft_rate_rank },
    nTeams: d.n_teams,
    fga,
  };
}

/// A D-I rank as the shared gradient's 0..1 input: rank 1 (the best on its
/// side of the ball) is green, the last rank red.
export const rankColor = (rank: number, nTeams: number) =>
  efficiencyColor(nTeams > 1 ? 1 - (rank - 1) / (nTeams - 1) : null);

export const fmtPct = (v: number | null, digits = 1) =>
  v == null ? '—' : `${(v * 100).toFixed(digits)}%`;
