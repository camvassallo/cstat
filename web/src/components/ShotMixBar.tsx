import { fmtPct, ZONE_LABELS, type ZoneKey } from './shotEfficiency';

type FgZone = Exclude<ZoneKey, 'ft'>;
const FG_ZONES: FgZone[] = ['rim', 'mid', 'tp'];

/// The rates half of a team shot chart, under the court: the shot mix as a
/// share of FGA, the D-I average mix beneath it when there is one, and the
/// free-throw rate. Hovering a segment (or the FT rate) opens the same zone
/// tooltip as the court.
export function ShotMixBar({
  title,
  shares,
  lgShares,
  colors,
  ftLabel,
  ftRate,
  ftRateColor,
  ftRateRank,
  hovered,
  onEnter,
  onLeave,
  onClick,
}: {
  title: string;
  shares: Record<FgZone, number>;
  /// D-I average shares; omitted when there is nothing to compare against.
  lgShares?: Record<FgZone, number | null> | null;
  colors: Record<FgZone, string>;
  ftLabel: string;
  ftRate: number | null;
  ftRateColor?: string;
  ftRateRank?: number | null;
  hovered: ZoneKey | null;
  onEnter: (z: ZoneKey) => () => void;
  onLeave: (z: ZoneKey) => () => void;
  onClick: (z: ZoneKey) => (e: React.MouseEvent) => void;
}) {
  return (
    <div className="mt-5 max-w-lg mx-auto px-1">
      <h4 className="text-sm font-semibold text-gray-300 mb-2">{title}</h4>
      <div className="flex h-7 rounded overflow-hidden bg-gray-900 gap-[2px]">
        {FG_ZONES.map((z) =>
          shares[z] > 0 ? (
            <div
              key={z}
              className="relative flex items-center justify-center text-[11px] font-semibold cursor-pointer transition-opacity"
              style={{
                width: `${shares[z] * 100}%`,
                background: colors[z],
                opacity: hovered === z ? 1 : 0.92,
                color: '#0b1220',
              }}
              onMouseEnter={onEnter(z)}
              onMouseLeave={onLeave(z)}
              onClick={onClick(z)}
            >
              {shares[z] >= 0.12 &&
                `${ZONE_LABELS[z]} ${(shares[z] * 100).toFixed(0)}%`}
            </div>
          ) : null,
        )}
      </div>
      {lgShares && (
        <div className="mt-1 flex h-2 rounded overflow-hidden bg-gray-900 gap-[2px]">
          {FG_ZONES.map((z) => {
            const share = lgShares[z] ?? 0;
            return share > 0 ? (
              <div
                key={z}
                className="bg-gray-600"
                style={{ width: `${share * 100}%` }}
                title={`D-I average: ${ZONE_LABELS[z]} ${(share * 100).toFixed(0)}%`}
              />
            ) : null;
          })}
        </div>
      )}
      <div className="mt-1 flex items-baseline justify-between text-[10px] text-gray-500">
        <span>% of FGA{lgShares && ' · D-I average below'}</span>
        <span
          className="tabular-nums cursor-pointer"
          onMouseEnter={onEnter('ft')}
          onMouseLeave={onLeave('ft')}
          onClick={onClick('ft')}
        >
          {ftLabel}{' '}
          <span className="text-gray-200 font-semibold" style={{ color: ftRateColor }}>
            {fmtPct(ftRate)}
          </span>
          {ftRateRank != null && ` · #${ftRateRank}`}
        </span>
      </div>
    </div>
  );
}
