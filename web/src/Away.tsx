import { awayWords } from "./hubs";
import { useHub } from "./live";

/**
 * The other Macs this app can't show whole now, by name (fleet phase 8):
 * asleep, on an older build, or not answering. What they serve this Mac
 * still shows, from its copy; what they don't is only counted.
 */
export function AwayMacs() {
  const hub = useHub();
  if (!hub.away.length) return null;
  return (
    <div className="away-macs">
      {hub.away.map((m) => (
        <p key={m.node} className="away-mac" role="status">
          {awayWords(m)}
        </p>
      ))}
    </div>
  );
}
