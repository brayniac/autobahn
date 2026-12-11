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

/** An integer with thousands separators, as the heatmaps show counts. */
export function num(v: number): string {
  return v.toLocaleString("en-US");
}
