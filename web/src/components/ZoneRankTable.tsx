import { fmtPct, type RankedZones, type ZoneKey } from './shotEfficiency';

/// The team-vs-D-I table in a team shot chart's zone tooltip: the zone's
/// percentage and (for a field-goal zone) its share of FGA, or for the FT
/// zone FT% and FT rate, each beside the D-I average and the team's rank.
/// `allowed` words it for the defense.
export function ZoneRankTable({
  zone,
  ranked,
  allowed,
}: {
  zone: ZoneKey;
  ranked: RankedZones;
  allowed: boolean;
}) {
  const z = ranked.zones[zone];
  const suffix = allowed ? ' allowed' : '';
  const rows: Array<[string, string, string, string]> =
    zone === 'ft'
      ? [
          [`FT%${suffix}`, fmtPct(z.rate), fmtPct(z.lgRate), `#${z.rank}`],
          [
            `FT rate${suffix}`,
            fmtPct(ranked.ftRate.value),
            fmtPct(ranked.ftRate.lg),
            `#${ranked.ftRate.rank}`,
          ],
        ]
      : [
          [`FG%${suffix}`, fmtPct(z.rate), fmtPct(z.lgRate), `#${z.rank}`],
          ['Share of FGA', fmtPct(z.share), fmtPct(z.lgShare), ''],
        ];
  const head = 'text-[10px] uppercase tracking-wider text-gray-500 text-right';
  return (
    <div className="grid grid-cols-[1fr_auto_auto_auto] gap-x-3 text-[11px] tabular-nums">
      <span />
      <span className={head}>Team</span>
      <span className={head}>D-I</span>
      <span className={head}>Rank</span>
      {rows.map(([label, team, lg, rank]) => (
        <Row key={label} label={label} team={team} lg={lg} rank={rank} />
      ))}
    </div>
  );
}

function Row({
  label,
  team,
  lg,
  rank,
}: {
  label: string;
  team: string;
  lg: string;
  rank: string;
}) {
  return (
    <>
      <span className="text-gray-300">{label}</span>
      <span className="text-gray-100 font-semibold text-right">{team}</span>
      <span className="text-gray-500 text-right">{lg}</span>
      <span className="text-gray-300 text-right">{rank}</span>
    </>
  );
}
