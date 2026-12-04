import { useId } from 'react';
import { ZONE_LABELS, type ZoneKey } from './shotEfficiency';

/// One zone as the court draws it: fill color, fill opacity (volume), and
/// the two text lines under the zone name.
export interface CourtZone {
  color: string;
  opacity: number;
  value: string;
  sub: string;
}

/// The half-court shared by the team shot charts (`TeamShotDiet` for the
/// offense, `TeamShotDefense` for what opponents shot). The caller decides
/// what each zone's color, opacity and labels mean; this only draws them and
/// reports hover / tap per zone.
export function TeamShotCourt({
  zones,
  ariaLabel,
  onEnter,
  onLeave,
  onClick,
}: {
  zones: Record<ZoneKey, CourtZone>;
  ariaLabel: string;
  onEnter: (z: ZoneKey) => () => void;
  onLeave: (z: ZoneKey) => () => void;
  onClick: (z: ZoneKey) => (e: React.MouseEvent) => void;
}) {
  const filterId = `team-zone-glow-${useId().replace(/:/g, '')}`;
  const cx = 150;
  const hoopY = 14;
  const handlers = (z: ZoneKey) => ({
    style: { cursor: 'pointer' },
    onMouseEnter: onEnter(z),
    onMouseLeave: onLeave(z),
    onClick: onClick(z),
  });

  return (
    <svg
      viewBox="0 0 300 200"
      className="w-full max-w-lg mx-auto block"
      role="img"
      aria-label={ariaLabel}
    >
      <defs>
        <filter id={filterId} x="-20%" y="-20%" width="140%" height="140%">
          <feGaussianBlur in="SourceGraphic" stdDeviation="3" result="blur" />
          <feMerge>
            <feMergeNode in="blur" />
            <feMergeNode in="SourceGraphic" />
          </feMerge>
        </filter>
      </defs>

      <rect x="0" y="0" width="300" height="200" rx="6" fill="#1f2937" />

      <g filter={`url(#${filterId})`}>
        {/* 3PT zone — full backdrop, drawn first so the mid and rim shapes
            layer on top and take their own hovers. Its hit target is the
            visible region the other zones don't cover. */}
        <rect
          x="10"
          y="0"
          width="280"
          height="200"
          fill={zones.tp.color}
          opacity={zones.tp.opacity}
          {...handlers('tp')}
        />
        <path
          d="M 22 0 L 22 72 A 138 138 0 0 0 278 72 L 278 0 Z"
          fill={zones.mid.color}
          opacity={zones.mid.opacity}
          {...handlers('mid')}
        />
        <rect
          x="105"
          y="0"
          width="90"
          height="108"
          fill={zones.rim.color}
          opacity={zones.rim.opacity}
          {...handlers('rim')}
        />
        <path
          d="M 105 108 A 45 45 0 0 0 195 108"
          fill={zones.ft.color}
          opacity={zones.ft.opacity}
          {...handlers('ft')}
        />
      </g>

      {/* Court outlines (non-interactive) */}
      <g style={{ pointerEvents: 'none' }}>
        <rect x="10" y="0" width="280" height="200" fill="none" stroke="rgba(255,255,255,0.35)" strokeWidth="1" />
        <line x1="10" y1="0" x2="290" y2="0" stroke="rgba(255,255,255,0.5)" strokeWidth="1.5" />
        <rect x="105" y="0" width="90" height="108" fill="none" stroke="rgba(255,255,255,0.3)" strokeWidth="0.75" />
        <path d="M 105 108 A 45 45 0 0 0 195 108" fill="none" stroke="rgba(255,255,255,0.3)" strokeWidth="0.75" />
        <path d="M 22 0 L 22 72 A 138 138 0 0 0 278 72 L 278 0" fill="none" stroke="rgba(255,255,255,0.35)" strokeWidth="1" />
        <path d={`M ${cx - 20} ${hoopY} A 20 20 0 0 0 ${cx + 20} ${hoopY}`} fill="none" stroke="rgba(255,255,255,0.3)" strokeWidth="0.75" />
        <circle cx={cx} cy={hoopY} r="5" fill="none" stroke="#f97316" strokeWidth="1.5" />
        <line x1={cx - 15} y1={hoopY - 6} x2={cx + 15} y2={hoopY - 6} stroke="rgba(255,255,255,0.4)" strokeWidth="1.5" />
      </g>

      {/* Labels (non-interactive so hover passes through to the zones). */}
      <g style={{ filter: 'drop-shadow(0 1px 2px rgba(0,0,0,0.8))', pointerEvents: 'none' }}>
        <ZoneText x={cx} y={48} name={ZONE_LABELS.rim} zone={zones.rim} />
        <ZoneText x={cx} y={123} name={ZONE_LABELS.ft} zone={zones.ft} small />
        <ZoneText x={232} y={55} name={ZONE_LABELS.mid} zone={zones.mid} />
        <ZoneText x={50} y={155} name={ZONE_LABELS.tp} zone={zones.tp} />
      </g>
    </svg>
  );
}

function ZoneText({
  x,
  y,
  name,
  zone,
  small = false,
}: {
  x: number;
  y: number;
  name: string;
  zone: CourtZone;
  small?: boolean;
}) {
  // The FT semicircle is shallower, so its lines sit closer together.
  const [d1, d2] = small ? [11, 21] : [13, 25];
  return (
    <>
      <text x={x} y={y} textAnchor="middle" fill="white" fontSize={small ? 10 : 11} fontWeight="600">
        {name}
      </text>
      <text x={x} y={y + d1} textAnchor="middle" fill="white" fontSize={small ? 9 : 10} opacity="0.9">
        {zone.value}
      </text>
      <text x={x} y={y + d2} textAnchor="middle" fill="white" fontSize="8" opacity="0.7">
        {zone.sub}
      </text>
    </>
  );
}

