import type { JSX } from "solid-js";
import { Show, createSignal, onCleanup, onMount } from "solid-js";

/**
 * Brand glyphs and illustrations: the tandem orbit mark, a few line icons, and the orbit
 * illustration used by empty states. All inline SVG, coloured through theme variables
 * (see `styles/theme.css`: --orbit, --star, --star-alt, --comet), so they follow the theme.
 */

/** The tandem mark: two bodies riding one orbit. Inside a `.brand`, each hover of the brand
 * turns it another half revolution (it keeps going, never winds back). */
export function OrbitMark(props: { size?: number; class?: string }) {
  const s = () => props.size ?? 24;
  const [turns, setTurns] = createSignal(0);
  let el: SVGSVGElement | undefined;
  onMount(() => {
    const brand = el?.closest(".brand");
    if (!brand) return;
    const spin = () => setTurns((t) => t + 1);
    brand.addEventListener("pointerenter", spin);
    onCleanup(() => brand.removeEventListener("pointerenter", spin));
  });
  return (
    <svg
      ref={el}
      class={`orbit-mark ${props.class ?? ""}`}
      style={turns() ? { transform: `rotate(${turns() * 180}deg)` } : undefined}
      width={s()}
      height={s()}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
    >
      <g transform="rotate(-32 12 12)">
        <ellipse class="orbit-mark-ring" cx="12" cy="12" rx="10.2" ry="5.4" stroke-width="1.4" />
        <circle class="orbit-mark-a" cx="1.8" cy="12" r="2.6" />
        <circle class="orbit-mark-b" cx="22.2" cy="12" r="1.9" />
      </g>
    </svg>
  );
}

export type IconName =
  | "pulse"
  | "sliders"
  | "clip"
  | "close"
  | "stop"
  | "arrow-up"
  | "arrow-down"
  | "plus"
  | "more"
  | "chevron-right"
  | "chevron-down"
  | "chevron-left"
  | "pin"
  | "refresh"
  | "undo"
  | "copy"
  | "branch"
  | "check"
  | "warning"
  | "tool"
  | "prompt"
  | "pencil"
  | "exchange"
  | "search"
  | "subagent"
  | "thought"
  | "artifact"
  | "dot";

const ICON_PATHS: Record<IconName, JSX.Element> = {
  // A flight telemetry trace: diagnostics.
  pulse: <path d="M1.5 8.5h2.6l1.7-4.6 2.9 8.4 2-5.6 1 1.8h2.8" />,
  sliders: (
    <>
      <path d="M2 4.5h5.2M10.8 4.5H14M2 11.5h2.2M7.8 11.5H14" />
      <circle cx="9" cy="4.5" r="1.8" />
      <circle cx="6" cy="11.5" r="1.8" />
    </>
  ),
  clip: <path d="M13 7.4 8 12.3a3 3 0 0 1-4.3-4.2l5.2-5.2a2 2 0 0 1 2.9 2.8L6.7 10.8a1 1 0 0 1-1.5-1.4l4.5-4.5" />,
  close: <path d="m4 4 8 8M12 4l-8 8" />,
  stop: <rect x="4" y="4" width="8" height="8" rx="1.6" fill="currentColor" stroke="none" />,
  "arrow-up": <path d="M8 13V3.5M3.8 7.4 8 3.2l4.2 4.2" />,
  "arrow-down": <path d="M8 3v9.5M3.8 8.6 8 12.8l4.2-4.2" />,
  plus: <path d="M8 3.5v9M3.5 8h9" />,
  more: (
    <g fill="currentColor" stroke="none">
      <circle cx="3.2" cy="8" r="1.25" />
      <circle cx="8" cy="8" r="1.25" />
      <circle cx="12.8" cy="8" r="1.25" />
    </g>
  ),
  "chevron-right": <path d="m6 3.8 4.2 4.2L6 12.2" />,
  "chevron-down": <path d="m3.8 6 4.2 4.2L12.2 6" />,
  "chevron-left": <path d="M10 3.8 5.8 8l4.2 4.2" />,
  pin: <path d="M9.7 2.2 13.8 6.3l-1.9.5-2.3 2.3.3 2.8-1.1 1.1-5.8-5.8 1.1-1.1 2.8.3 2.3-2.3zM5.9 10.1l-3.4 3.4" />,
  refresh: <path d="M13 8a5 5 0 1 1-1.6-3.7M13 2.3v2.9h-2.9" />,
  // A hook back: revert to an earlier point.
  undo: <path d="M3.2 6.5h6.3a3.5 3.5 0 0 1 0 7H6M5.9 3.8 3.2 6.5l2.7 2.7" />,
  copy: (
    <>
      <rect x="5.5" y="5.5" width="8" height="8" rx="1.6" />
      <path d="M10.5 3.6A1.6 1.6 0 0 0 9 2.5H4.1a1.6 1.6 0 0 0-1.6 1.6V9a1.6 1.6 0 0 0 1.1 1.5" />
    </>
  ),
  // A branch leaving the trunk: worktrees.
  branch: (
    <>
      <path d="M4.5 5.3v5.4M11.5 7.3c0 2.6-7 1.1-7 3.4" />
      <circle cx="4.5" cy="3.6" r="1.7" />
      <circle cx="4.5" cy="12.4" r="1.7" />
      <circle cx="11.5" cy="5.6" r="1.7" />
    </>
  ),
  check: <path d="m3.3 8.6 3.1 3.1 6.3-7.2" />,
  warning: <path d="M8 2.4 14.2 13H1.8zM8 6.6v3M8 11.3v.1" />,
  tool: (
    <path
      transform="scale(0.6667)"
      stroke-width="2.25"
      d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"
    />
  ),
  // A shell prompt: commands and terminals.
  prompt: <path d="m3 4.6 3.4 3.4L3 11.4M8.6 11.8H13" />,
  pencil: <path d="m11.1 2.6 2.3 2.3-7.7 7.7-3.1.8.8-3.1zM9.6 4.1l2.3 2.3" />,
  exchange: <path d="M2.5 5.4h10.6M10.5 2.8l2.6 2.6-2.6 2.6M13.5 10.6H2.9M5.5 8l-2.6 2.6 2.6 2.6" />,
  search: (
    <>
      <circle cx="7" cy="7" r="4.3" />
      <path d="m10.2 10.2 3.3 3.3" />
    </>
  ),
  subagent: <path d="M3.5 2.8v5.6a2 2 0 0 0 2 2h7M9.7 7.5l2.9 2.9-2.9 2.9" />,
  // A faint orbit: reasoning.
  thought: (
    <>
      <circle cx="8" cy="8" r="5.3" stroke-dasharray="1.4 2.76" />
      <circle cx="8" cy="8" r="1.2" fill="currentColor" stroke="none" />
    </>
  ),
  // A page with a folded corner: artifacts.
  artifact: (
    <>
      <path d="M3.2 2.4h6.3l3.3 3.3v7.9H3.2z" />
      <path d="M9.5 2.4v3.3h3.3M5.4 8.4h5.2M5.4 11h3.4" />
    </>
  ),
  dot: <circle cx="8" cy="8" r="1.6" fill="currentColor" stroke="none" />,
};

/** A 16px line icon that takes the text colour. Decorative: label the control, not the icon. */
/**
 * The icon's shapes, copied: `ICON_PATHS` holds DOM nodes made once, and inserting the same
 * node into a second icon would move it out of the first (two chevrons on screen, one blank).
 */
function iconShapes(name: IconName): Node[] {
  const v = ICON_PATHS[name] as unknown;
  const nodes = (Array.isArray(v) ? v.flat(Infinity) : [v]) as unknown[];
  return nodes.filter((n): n is Node => typeof Node !== "undefined" && n instanceof Node).map((n) => n.cloneNode(true));
}

export function Icon(props: { name: IconName; size?: number; class?: string }) {
  const s = () => props.size ?? 16;
  return (
    <svg
      class={`icon ${props.class ?? ""}`}
      width={s()}
      height={s()}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      stroke-width="1.5"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      {iconShapes(props.name)}
    </svg>
  );
}

function Sparkle(props: { x: number; y: number; r: number; class?: string }) {
  const { x, y, r } = props;
  return <path class={`orbit-art-spark ${props.class ?? ""}`} d={`M${x} ${y - r}Q${x} ${y} ${x + r} ${y}Q${x} ${y} ${x} ${y + r}Q${x} ${y} ${x - r} ${y}Q${x} ${y} ${x} ${y - r}Z`} />;
}

/**
 * A small planet with two orbits: a solid one carrying a slow moon and a dotted flight path
 * carrying a comet. The moon drifts unless the user asked for reduced motion.
 */
export function OrbitArt(props: { class?: string; width?: number }) {
  const w = () => props.width ?? 240;
  return (
    <svg class={`orbit-art ${props.class ?? ""}`} width={w()} height={(w() * 140) / 240} viewBox="0 0 240 140" fill="none" aria-hidden="true">
      <Sparkle x={34} y={26} r={6} />
      <Sparkle x={206} y={114} r={5} class="is-alt" />
      <Sparkle x={182} y={14} r={4} class="is-late" />
      <circle class="orbit-art-dust" cx="62" cy="118" r="1.2" />
      <circle class="orbit-art-dust" cx="222" cy="44" r="1.2" />
      <circle class="orbit-art-dust" cx="96" cy="14" r="1" />
      <circle class="orbit-art-dust" cx="18" cy="76" r="1" />
      <g transform="rotate(-14 120 74)">
        <ellipse class="orbit-art-ring" cx="120" cy="74" rx="98" ry="34" />
        <ellipse class="orbit-art-path" cx="120" cy="74" rx="60" ry="19" />
        <circle class="orbit-art-planet" cx="120" cy="74" r="13" />
        <path class="orbit-art-shine" d="M112.5 70.5a8.5 8.5 0 0 1 6-5.2" />
        <circle class="orbit-art-comet" cx="68" cy="83.5" r="3.4" />
        <circle class="orbit-art-moon" r="4.6" />
      </g>
    </svg>
  );
}

/** A centred empty state: orbit illustration, a serif line, and a sentence of help. */
export function EmptyState(props: { title: string; children?: JSX.Element; compact?: boolean; class?: string }) {
  return (
    <div class={`empty-state ${props.compact ? "is-compact" : ""} ${props.class ?? ""}`}>
      <OrbitArt width={props.compact ? 150 : 220} />
      <p class="empty-state-title">{props.title}</p>
      <Show when={props.children}>
        <p class="empty-state-body">{props.children}</p>
      </Show>
    </div>
  );
}
