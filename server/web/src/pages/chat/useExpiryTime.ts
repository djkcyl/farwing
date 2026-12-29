import { useEffect, useState } from 'react';

/// Chat deadlines are Unix seconds. Only re-render when the next mute or invitation expires.
export function useExpiryTime(deadlines: readonly (number | null | undefined)[]): number {
  const [now, setNow] = useState(() => Date.now());
  let next = Infinity;
  for (const at of deadlines) {
    if (at != null && at * 1000 > now) next = Math.min(next, at * 1000);
  }

  useEffect(() => {
    if (!Number.isFinite(next)) return;
    // A long-lived invitation can outlast the browser's signed 32-bit timer delay.
    const timer = window.setTimeout(() => setNow(Date.now()), Math.min(next - Date.now(), 2_147_483_647));
    return () => window.clearTimeout(timer);
  }, [next, now]);
  return now;
}
