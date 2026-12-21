/**
 * Window of a list whose rows have known heights (the phone thread list): which rows intersect
 * the viewport plus `overscan` rows on each side, and every row's offset. O(n) per change of
 * the row set, O(log n) per scroll.
 */
export interface RowWindow {
  indices: number[];
  offsets: number[];
  total: number;
}

export function rowOffsets(heights: readonly number[]): { offsets: number[]; total: number } {
  const offsets = new Array<number>(heights.length);
  let y = 0;
  for (let i = 0; i < heights.length; i++) {
    offsets[i] = y;
    y += heights[i]!;
  }
  return { offsets, total: y };
}

/** First index whose row ends below `y`. */
function firstBelow(offsets: readonly number[], heights: readonly number[], y: number): number {
  let lo = 0;
  let hi = offsets.length - 1;
  let ans = offsets.length;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    if (offsets[mid]! + heights[mid]! > y) {
      ans = mid;
      hi = mid - 1;
    } else lo = mid + 1;
  }
  return ans;
}

export function fixedRowWindow(heights: readonly number[], scrollTop: number, viewport: number, overscan = 4): RowWindow {
  const { offsets, total } = rowOffsets(heights);
  if (heights.length === 0) return { indices: [], offsets, total };
  const first = Math.max(0, firstBelow(offsets, heights, Math.max(0, scrollTop)) - overscan);
  const indices: number[] = [];
  const bottom = scrollTop + viewport;
  let after = 0;
  for (let i = first; i < heights.length; i++) {
    if (offsets[i]! >= bottom) {
      if (after++ >= overscan) break;
    }
    indices.push(i);
  }
  return { indices, offsets, total };
}
