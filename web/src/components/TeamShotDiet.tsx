import { useMemo, useState } from 'react';
import type { RosterEntry, TeamShotZones } from '../api/client';
import {
  efficiencyColor,
  fmtPct,
  rankColor,
  rankedZones,
  ZONE_LABELS,
  type RankedZones,
  type ZoneKey,
} from './shotEfficiency';
import { TeamShotCourt } from './TeamShotCourt';
import { ShotMixBar } from './ShotMixBar';
import { useDismissOnOutside } from './useDismissOnOutside';
import { ZoneRankTable } from './ZoneRankTable';

/// Team-aggregate version of `ShotDietCourt`. The court shows the team's
/// percentage in each zone, sized by its share of FGA; the shot mix and
/// free-throw rate live in the distribution bar below.
///
/// With `zones` (the team's row from `GET /api/teams/{id}/shot-zones`) the
/// numbers come from the team's games and every zone, and the FT rate, is
/// colored and labelled by its Division I rank. Without it (the what-if
/// matchups on Predict, whose rosters can mix seasons) they are summed from
/// the roster and colored through rough D-I bands, and the FT rate is left
/// uncolored since there is nothing to grade it against. Hovering or tapping any zone opens
/// a tooltip with the team aggregate for that zone plus a "who shoots
/// what" list — the rotation players who contributed most to that
/// zone, with their personal makes/attempts and FG%. The per-player
/// rows that used to sit beneath the court live here now: they only
/// surface when the user asks for them.
///
/// Players without Torvik shot data are surfaced via a footnote.

interface PlayerShotRow {
  player: RosterEntry;
  rim: number;
  mid: number;
  tp: number;
  ft: number;
  rimMade: number;
  midMade: number;
  tpMade: number;
  ftMade: number;
  totalShots: number;
}

interface TeamAggregate {
  rimAtt: number;
  midAtt: number;
  tpAtt: number;
  ftAtt: number;
  rimMade: number;
  midMade: number;
  tpMade: number;
  ftMade: number;
  totalFga: number;
}

/// Map a zone FG% to a 0..1 pseudo-percentile so we can re-use the
/// shared `efficiencyColor` gradient. The bands are rough D-I
/// averages ±~1 SD — calibrated to make "league-average" map near
/// 0.5 and elite ~0.9. Not as precise as a real percentile (we
/// don't compute team-level zone percentiles in the DB), but plenty
/// directional for the red→yellow→green visual.
function zonePctile(zone: ZoneKey, fgPct: number | null): number | null {
  if (fgPct == null) return null;
  const [lo, hi]: [number, number] =
    zone === 'rim'
      ? [55, 72]
      : zone === 'mid'
        ? [28, 46]
        : zone === 'tp'
          ? [28, 40]
          : [60, 82];
  const raw = (fgPct - lo) / (hi - lo);
  return Math.max(0, Math.min(1, raw));
}

export function TeamShotDiet({
  roster,
  zones,
}: {
  roster: RosterEntry[];
  zones?: TeamShotZones | null;
}) {
  const [hoveredZone, setHoveredZone] = useState<ZoneKey | null>(null);
  const popoverRef = useDismissOnOutside(hoveredZone !== null, () =>
    setHoveredZone(null),
  );

  const { team, players, missing } = useMemo(() => {
    const players: PlayerShotRow[] = [];
    const missing: RosterEntry[] = [];
    const team: TeamAggregate = {
      rimAtt: 0,
      midAtt: 0,
      tpAtt: 0,
      ftAtt: 0,
      rimMade: 0,
      midMade: 0,
      tpMade: 0,
      ftMade: 0,
      totalFga: 0,
    };

    for (const p of roster) {
      const rim = p.rim_attempted ?? 0;
      const mid = p.mid_attempted ?? 0;
      const tp = p.tpa ?? 0;
      const ft = p.fta ?? 0;
      const rimMade = p.rim_made ?? 0;
      const midMade = p.mid_made ?? 0;
      const tpMade = p.tpm ?? 0;
      const ftMade = p.ftm ?? 0;
      const totalShots = rim + mid + tp;

      if (rim + mid + tp + ft === 0) {
        /// Skip players with no shot data. Flag rotation-meaningful
        /// missing players via the footnote so users know the
        /// picture isn't complete for thin rosters / non-D1 arrivals.
        if ((p.minutes_per_game ?? 0) >= 5 && p.games_played >= 5) {
          missing.push(p);
        }
        continue;
      }
      players.push({
        player: p,
        rim,
        mid,
        tp,
        ft,
        rimMade,
        midMade,
        tpMade,
        ftMade,
        totalShots,
      });
      team.rimAtt += rim;
      team.midAtt += mid;
      team.tpAtt += tp;
      team.ftAtt += ft;
      team.rimMade += rimMade;
      team.midMade += midMade;
      team.tpMade += tpMade;
      team.ftMade += ftMade;
    }
    team.totalFga = team.rimAtt + team.midAtt + team.tpAtt;
    return { team, players, missing };
  }, [roster]);

  const ranked: RankedZones | null =
    zones && zones.rim_att + zones.mid_att + zones.tp_att > 0
      ? rankedZones(zones)
      : null;

  if (team.totalFga === 0 && !ranked) {
    return (
      <div className="text-xs text-gray-500 italic">
        No shot-zone data available for this roster.
      </div>
    );
  }

  // Per-zone totals: the team's games when ranked, else the roster sum.
  const zoneAgg = (zone: ZoneKey) => {
    if (ranked) {
      const z = ranked.zones[zone];
      return { att: z.att, made: z.made };
    }
    const att =
      zone === 'rim' ? team.rimAtt
      : zone === 'mid' ? team.midAtt
      : zone === 'tp' ? team.tpAtt
      : team.ftAtt;
    const made =
      zone === 'rim' ? team.rimMade
      : zone === 'mid' ? team.midMade
      : zone === 'tp' ? team.tpMade
      : team.ftMade;
    return { att, made };
  };
  const fga = ranked ? ranked.fga : team.totalFga;
  const rate = (zone: ZoneKey) => {
    const { att, made } = zoneAgg(zone);
    return att > 0 ? made / att : null;
  };
  const share = (zone: ZoneKey) => (fga > 0 ? zoneAgg(zone).att / fga : 0);
  const ftRate = fga > 0 ? zoneAgg('ft').att / fga : null;

  // Volume opacity per zone — share of team FGA. Matches the
  // ShotDietCourt scaling so "high-volume" zones read as bright.
  const volOpacity = (zone: ZoneKey) => Math.min(0.4 + share(zone) * 1.2, 0.95);

  const color = (zone: ZoneKey) => {
    if (ranked) return rankColor(ranked.zones[zone].rank, ranked.nTeams);
    const r = rate(zone);
    return efficiencyColor(zonePctile(zone, r == null ? null : r * 100));
  };
  const ftRateColor = ranked
    ? rankColor(ranked.ftRate.rank, ranked.nTeams)
    : undefined;

  const courtZone = (zone: ZoneKey) => ({
    color: color(zone),
    // Fixed opacity for FT rather than `volOpacity`: FT isn't a field-goal
    // attempt, so a volume share of FGA doesn't translate.
    opacity: zone === 'ft' ? 0.65 : volOpacity(zone),
    value: fmtPct(rate(zone)),
    sub: ranked ? `#${ranked.zones[zone].rank}` : '',
  });

  const topContributors = (zone: ZoneKey) => {
    const rows = players
      .map((p) => {
        const att =
          zone === 'rim' ? p.rim
          : zone === 'mid' ? p.mid
          : zone === 'tp' ? p.tp
          : p.ft;
        const made =
          zone === 'rim' ? p.rimMade
          : zone === 'mid' ? p.midMade
          : zone === 'tp' ? p.tpMade
          : p.ftMade;
        return { player: p.player, att, made };
      })
      .filter((r) => r.att > 0)
      .sort((a, b) => b.att - a.att)
      .slice(0, 5);
    return rows;
  };

  const popover = hoveredZone ? (
    <div
      className="pointer-events-none absolute z-30 bg-gray-900 border border-gray-700 rounded-lg shadow-xl px-3 py-2 text-left"
      style={{
        top: '100%',
        left: '50%',
        transform: 'translate(-50%, 0.5rem)',
        minWidth: '18rem',
        maxWidth: '22rem',
      }}
    >
      <ZoneTooltip
        zone={hoveredZone}
        agg={zoneAgg(hoveredZone)}
        ftRate={ftRate}
        share={share(hoveredZone)}
        ranked={ranked}
        contributors={topContributors(hoveredZone)}
      />
    </div>
  ) : null;

  const onZoneEnter = (z: ZoneKey) => () => setHoveredZone(z);
  const onZoneLeave = (z: ZoneKey) => () =>
    setHoveredZone((h) => (h === z ? null : h));
  const onZoneClick = (z: ZoneKey) => (e: React.MouseEvent) => {
    e.stopPropagation();
    setHoveredZone((h) => (h === z ? null : z));
  };

  return (
    <div
      className="relative"
      ref={(node) => {
        popoverRef.current = node;
      }}
    >
      <TeamShotCourt
        ariaLabel="Team shot diet on basketball court"
        zones={{
          rim: courtZone('rim'),
          mid: courtZone('mid'),
          tp: courtZone('tp'),
          ft: courtZone('ft'),
        }}
        onEnter={onZoneEnter}
        onLeave={onZoneLeave}
        onClick={onZoneClick}
      />

      {/* The rates half of the panel: shot mix as a share of FGA (FT is
          not a field-goal attempt, so it stays out of the bar and shows as
          FT rate instead), with the D-I average mix beneath when ranked. */}
      <ShotMixBar
        title="Shot Distribution"
        shares={{ rim: share('rim'), mid: share('mid'), tp: share('tp') }}
        lgShares={
          ranked
            ? {
                rim: ranked.zones.rim.lgShare,
                mid: ranked.zones.mid.lgShare,
                tp: ranked.zones.tp.lgShare,
              }
            : null
        }
        colors={{ rim: color('rim'), mid: color('mid'), tp: color('tp') }}
        ftLabel="FT rate"
        ftRate={ftRate}
        ftRateColor={ftRateColor}
        ftRateRank={ranked?.ftRate.rank}
        hovered={hoveredZone}
        onEnter={onZoneEnter}
        onLeave={onZoneLeave}
        onClick={onZoneClick}
      />

      {popover}

      {missing.length > 0 && (
        <div className="mt-3 text-[10px] text-gray-500 text-center">
          +{missing.length} rotation player
          {missing.length === 1 ? '' : 's'} missing shot data:{' '}
          {missing
            .slice(0, 3)
            .map((p) => p.name)
            .join(', ')}
          {missing.length > 3 && ` (+${missing.length - 3} more)`}
        </div>
      )}

      <div className="mt-2 text-[10px] text-gray-500 text-center">
        Hover or tap a zone for the per-player breakdown
      </div>
    </div>
  );
}

function ZoneTooltip({
  zone,
  agg,
  ftRate,
  share,
  ranked,
  contributors,
}: {
  zone: ZoneKey;
  agg: { att: number; made: number };
  ftRate: number | null;
  share: number;
  ranked: RankedZones | null;
  contributors: Array<{ player: RosterEntry; att: number; made: number }>;
}) {
  const pct = agg.att > 0 ? (agg.made / agg.att) * 100 : null;
  // Unranked, the share (or FT rate) goes in the header; ranked, the table
  // below carries it beside the D-I average and rank.
  const shareLabel = ranked
    ? null
    : zone === 'ft'
      ? `${fmtPct(ftRate)} FT rate`
      : `${fmtPct(share)} of FGA`;
  return (
    <>
      <div className="flex items-baseline justify-between gap-2 mb-0.5">
        <span className="text-xs font-bold text-gray-100">
          {ZONE_LABELS[zone]}
        </span>
        <span className="text-[11px] text-gray-200 tabular-nums font-semibold">
          {ranked ? `of ${ranked.nTeams} teams` : shareLabel}
        </span>
      </div>
      <div className="text-[11px] text-gray-300 tabular-nums">
        {Math.round(agg.made)} / {Math.round(agg.att)}
        {!ranked && pct != null && ` · ${pct.toFixed(1)}% ${zone === 'ft' ? 'FT' : 'FG'}`}
      </div>
      {ranked && (
        <div className="mt-1.5 pt-1.5 border-t border-gray-800">
          <ZoneRankTable zone={zone} ranked={ranked} allowed={false} />
        </div>
      )}
      {contributors.length > 0 && (
        <div className="mt-1.5 pt-1.5 border-t border-gray-800">
          <div className="text-[10px] uppercase tracking-wider text-gray-500 mb-1">
            Top contributors
          </div>
          {contributors.map((c) => {
            const pct = c.att > 0 ? (c.made / c.att) * 100 : null;
            return (
              <div
                key={c.player.player_id}
                className="flex items-baseline justify-between gap-2 text-[11px]"
              >
                <span className="text-gray-200 truncate flex-1">
                  {c.player.name}
                </span>
                <span className="text-gray-500 tabular-nums">
                  {Math.round(c.made)}/{Math.round(c.att)}
                  {pct != null && ` · ${pct.toFixed(0)}%`}
                </span>
              </div>
            );
          })}
        </div>
      )}
    </>
  );
}
