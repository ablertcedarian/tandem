import { createMemo } from "solid-js";
import { encode } from "uqr";

/**
 * A QR code as one SVG path (dark modules only), drawn dark-on-light whatever the theme so any
 * phone camera reads it. The text never leaves this component.
 */
export function QrCode(props: { text: string; size?: number; label: string }) {
  const qr = createMemo(() => encode(props.text, { ecc: "M", border: 2 }));
  const path = createMemo(() => {
    const { data } = qr();
    let d = "";
    for (let y = 0; y < data.length; y++) {
      const row = data[y]!;
      for (let x = 0; x < row.length; x++) if (row[x]) d += `M${x} ${y}h1v1h-1z`;
    }
    return d;
  });
  return (
    <svg
      class="qr"
      role="img"
      aria-label={props.label}
      width={props.size ?? 240}
      height={props.size ?? 240}
      viewBox={`0 0 ${qr().size} ${qr().size}`}
      shape-rendering="crispEdges"
      data-testid="pairing-qr"
    >
      <rect width={qr().size} height={qr().size} fill="#fff" />
      <path d={path()} fill="#000" />
    </svg>
  );
}
