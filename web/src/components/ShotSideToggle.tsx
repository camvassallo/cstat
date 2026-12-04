/// Which side of the ball a team shot chart shows.
export type ShotSide = 'off' | 'def';

/// The Offense / Defense switch on the team shot charts (team page and
/// Predict). A side with no data is shown disabled rather than hidden, so the
/// control doesn't jump around between teams.
export function ShotSideToggle({
  side,
  onChange,
  offEnabled,
  defEnabled,
}: {
  side: ShotSide;
  onChange: (side: ShotSide) => void;
  offEnabled: boolean;
  defEnabled: boolean;
}) {
  const sides = [
    { key: 'off' as const, label: 'Offense', enabled: offEnabled },
    { key: 'def' as const, label: 'Defense', enabled: defEnabled },
  ];
  return (
    <div className="inline-flex items-center rounded-md border border-gray-700 overflow-hidden text-xs">
      {sides.map((s) => (
        <button
          key={s.key}
          onClick={() => onChange(s.key)}
          disabled={!s.enabled}
          className={`px-3 py-1 ${
            side === s.key
              ? 'bg-blue-600 text-white'
              : s.enabled
                ? 'bg-gray-900 text-gray-300 hover:bg-gray-800'
                : 'bg-gray-900 text-gray-600 cursor-not-allowed'
          }`}
        >
          {s.label}
        </button>
      ))}
    </div>
  );
}
