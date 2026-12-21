/**
 * Command palette matching (R6 §3.19): a substring match ranks by where it starts, a
 * subsequence match ("nwthr" → "new thread") ranks after every substring match.
 * Returns null when the text does not match.
 */
export function matchScore(text: string, query: string): number | null {
  const q = query.trim().toLowerCase();
  if (!q) return 0;
  const t = text.toLowerCase();
  const at = t.indexOf(q);
  if (at >= 0) return at === 0 ? 0 : /\W/.test(t[at - 1]!) ? 1 + at / 1000 : 2 + at / 1000;
  let i = 0;
  let gaps = 0;
  for (const ch of t) {
    if (i < q.length && ch === q[i]) i++;
    else if (i > 0 && i < q.length) gaps++;
  }
  return i === q.length ? 10 + gaps : null;
}

/** Items that match, best first; ties keep their input order. */
export function rank<T>(items: readonly T[], text: (t: T) => string, query: string, limit = 20): T[] {
  return items
    .map((item, idx) => ({ item, idx, s: matchScore(text(item), query) }))
    .filter((x): x is { item: T; idx: number; s: number } => x.s !== null)
    .sort((a, b) => a.s - b.s || a.idx - b.idx)
    .slice(0, limit)
    .map((x) => x.item);
}
