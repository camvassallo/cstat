import { useState } from 'react';
import type { TeamShotZones } from '../api/client';
import {
  fmtPct,
  rankColor,
  rankedZones,
  ZONE_LABELS,
  type ZoneKey,
} from './shotEfficiency';
import { TeamShotCourt } from './TeamShotCourt';
import { ShotMixBar } from './ShotMixBar';
import { useDismissOnOutside } from './useDismissOnOutside';
import { ZoneRankTable } from './ZoneRankTable';

/// The defensive twin of `TeamShotDiet`: what opponents shot against this
/// team, by zone. The court shows percentages allowed, each zone sized by the
/// share of opponents' shots taken there and colored by its Division I rank,
/// green for the stingiest. The shot mix and free-throw rate allowed live in
/// the distribution bar below.

export function TeamShotDefense({ defense }: { defense: TeamShotZones }) {
  const [hoveredZone, setHoveredZone] = useState<ZoneKey | null>(null);
  const popoverRef = useDismissOnOutside(hoveredZone !== null, () =>
    setHoveredZone(null),
  );

  const ranked = rankedZones(defense);
  if (ranked.fga === 0) {
    return (
      <div className="text-xs text-gray-500 italic">
        No opponent shot data for this season yet.
      </div>
    );
  }
  const { zones, nTeams } = ranked;

  const color = (z: ZoneKey) => rankColor(zones[z].rank, nTeams);
  // Same volume scaling as the offensive chart, so the two read alike.
  const volOpacity = (share: number | null) =>
    share == null ? 0.65 : Math.min(0.4 + share * 1.2, 0.95);
  const courtZone = (z: ZoneKey) => ({
    color: color(z),
    opacity: volOpacity(zones[z].share),
    value: fmtPct(zones[z].rate),
    sub: `#${zones[z].rank}`,
  });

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
        ariaLabel="Opponent shots allowed on basketball court"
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

      <ShotMixBar
        title="Opponent Shot Distribution"
        shares={{
          rim: zones.rim.share ?? 0,
          mid: zones.mid.share ?? 0,
          tp: zones.tp.share ?? 0,
        }}
        lgShares={{
          rim: zones.rim.lgShare,
          mid: zones.mid.lgShare,
          tp: zones.tp.lgShare,
        }}
        colors={{ rim: color('rim'), mid: color('mid'), tp: color('tp') }}
        ftLabel="FT rate allowed"
        ftRate={ranked.ftRate.value}
        ftRateColor={rankColor(ranked.ftRate.rank, nTeams)}
        ftRateRank={ranked.ftRate.rank}
        hovered={hoveredZone}
        onEnter={onZoneEnter}
        onLeave={onZoneLeave}
        onClick={onZoneClick}
      />

      {hoveredZone && (
        <div
          className="pointer-events-none absolute z-30 bg-gray-900 border border-gray-700 rounded-lg shadow-xl px-3 py-2 text-left"
          style={{
            top: '100%',
            left: '50%',
            transform: 'translate(-50%, 0.5rem)',
            minWidth: '17rem',
            maxWidth: '21rem',
          }}
        >
          <div className="flex items-baseline justify-between gap-2 mb-0.5">
            <span className="text-xs font-bold text-gray-100">
              {ZONE_LABELS[hoveredZone]} defense
            </span>
            <span className="text-[11px] text-gray-400 tabular-nums">
              of {nTeams} teams
            </span>
          </div>
          <div className="text-[11px] text-gray-300 tabular-nums">
            Opponents {zones[hoveredZone].made} / {zones[hoveredZone].att}
          </div>
          <div className="mt-1.5 pt-1.5 border-t border-gray-800">
            <ZoneRankTable zone={hoveredZone} ranked={ranked} allowed />
          </div>
        </div>
      )}

      <div className="mt-3 text-[10px] text-gray-500 text-center">
        Hover or tap a zone for the D-I comparison
      </div>
    </div>
  );
}
