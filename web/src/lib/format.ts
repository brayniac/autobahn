// Rust's {:.2} rounds an exact tie (an odd multiple of 1/8) to even;
// toFixed rounds it up.
export function usd(v: number): string {
  const e = v * 8;
  if (Number.isInteger(e) && e % 2 !== 0) {
    const c = Math.trunc(v * 100);
    return ((c % 2 === 0 ? c : c + Math.sign(v)) / 100).toFixed(2);
  }
  return v.toFixed(2);
}

/** Format a notional USD total with its costed-record count when only some
 * records have a recorded cost, or "-" when none do. */
export function costSummary(
  costUsd: number | null,
  withCost: number,
  records: number,
): string {
  if (costUsd === null) return "-";
  return withCost < records
    ? `${usd(costUsd)} (${withCost}/${records})`
    : usd(costUsd);
}

/** An integer with thousands separators, as the heatmaps show counts. */
export function num(v: number): string {
  return v.toLocaleString("en-US");
}

/** A run time: seconds under a minute, else whole minutes. */
export function duration(ms: number): string {
  return ms < 60_000
    ? `${Math.round(ms / 1000)} s`
    : `${Math.round(ms / 60_000)} min`;
}

/** A rate with its sample: "50% (1/2)", or "-" with no sample. */
export function rate(part: number, whole: number): string {
  return whole === 0
    ? "-"
    : `${Math.round((100 * part) / whole)}% (${part}/${whole})`;
}
