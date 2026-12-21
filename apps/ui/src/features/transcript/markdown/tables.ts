/**
 * Resizable columns for markdown tables. Each header cell gets a grab handle on its right edge:
 * drag it to set that column's width, double-click it to go back to automatic widths. The first
 * drag freezes every column at its current width (`table-layout: fixed`), so moving one edge
 * never reflows the others. Idempotent: run it again after a block's HTML is replaced.
 */
export function enhanceTables(root: HTMLElement): void {
  for (const table of root.querySelectorAll<HTMLTableElement>("table")) {
    if (table.dataset.resizable) continue;
    table.dataset.resizable = "1";
    if (!table.parentElement?.classList.contains("md-table")) {
      const scroll = document.createElement("div");
      scroll.className = "md-table";
      table.replaceWith(scroll);
      scroll.appendChild(table);
    }
    const heads = headerCells(table);
    proseWidths(table, heads);
    heads.forEach((th, i) => {
      const grip = document.createElement("span");
      grip.className = "col-grip";
      grip.setAttribute("aria-hidden", "true");
      grip.title = "Drag to resize · double-click to reset";
      grip.addEventListener("pointerdown", (e) => startDrag(e, table, i));
      grip.addEventListener("dblclick", (e) => {
        e.preventDefault();
        reset(table);
      });
      th.appendChild(grip);
    });
  }
}

function headerCells(table: HTMLTableElement): HTMLTableCellElement[] {
  const row = table.tHead?.rows[0] ?? table.rows[0];
  return row ? Array.from(row.cells) : [];
}

/**
 * A table too wide for its column shrinks every column to its longest word, which squeezes
 * sentences into a sliver and makes rows very tall (a phone, a narrow pane). Columns that hold
 * prose get a floor instead, so they stay readable and the table scrolls sideways.
 */
function proseWidths(table: HTMLTableElement, heads: HTMLTableCellElement[]): void {
  const longest = heads.map(() => 0);
  for (const row of Array.from(table.rows).slice(0, 200)) {
    Array.from(row.cells).forEach((cell, i) => {
      if (i < longest.length) longest[i] = Math.max(longest[i]!, (cell.textContent ?? "").length);
    });
  }
  heads.forEach((th, i) => {
    const n = longest[i]!;
    if (n > 80) th.style.minWidth = "min(24em, 78vw)";
    else if (n > 32) th.style.minWidth = "min(14em, 52vw)";
  });
}

const MIN = 48;

function freeze(table: HTMLTableElement): HTMLTableCellElement[] {
  const heads = headerCells(table);
  if (!table.classList.contains("is-sized")) {
    const widths = heads.map((th) => th.getBoundingClientRect().width);
    heads.forEach((th, i) => {
      th.style.width = `${Math.round(widths[i]!)}px`;
      th.style.minWidth = "";
    });
    table.style.width = `${Math.round(widths.reduce((a, b) => a + b, 0))}px`;
    table.classList.add("is-sized");
  }
  return heads;
}

function startDrag(e: PointerEvent, table: HTMLTableElement, col: number): void {
  if (e.button !== 0) return;
  e.preventDefault();
  e.stopPropagation();
  const heads = freeze(table);
  const th = heads[col]!;
  const grip = e.currentTarget as HTMLElement;
  grip.setPointerCapture(e.pointerId);
  grip.classList.add("is-dragging");
  const startX = e.clientX;
  const startW = th.getBoundingClientRect().width;
  const startTable = table.getBoundingClientRect().width;
  const move = (ev: PointerEvent) => {
    const w = Math.max(MIN, Math.round(startW + ev.clientX - startX));
    th.style.width = `${w}px`;
    table.style.width = `${Math.round(startTable + (w - startW))}px`;
  };
  const end = () => {
    grip.classList.remove("is-dragging");
    grip.removeEventListener("pointermove", move);
    grip.removeEventListener("pointerup", end);
    grip.removeEventListener("pointercancel", end);
  };
  grip.addEventListener("pointermove", move);
  grip.addEventListener("pointerup", end);
  grip.addEventListener("pointercancel", end);
}

function reset(table: HTMLTableElement): void {
  table.classList.remove("is-sized");
  table.style.width = "";
  const heads = headerCells(table);
  for (const th of heads) th.style.width = "";
  proseWidths(table, heads);
}
