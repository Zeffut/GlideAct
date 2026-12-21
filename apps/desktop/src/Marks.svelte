<script lang="ts">
  // Drawn over a whole screen to show the user where something is. The window
  // lets clicks through; every mark fades by itself.
  import { onMount } from "svelte";
  import { api, onMark } from "./lib/api";
  import type { ShownMark } from "./lib/types";

  type Live = ShownMark & { leaving: boolean };
  let marks = $state<Live[]>([]);
  let width = $state(window.innerWidth);
  let height = $state(window.innerHeight);

  const FADE_MS = 450;

  function add(m: ShownMark) {
    if (marks.some((k) => k.id === m.id)) return;
    marks.push({ ...m, leaving: false });
    const ms = m.seconds * 1000;
    setTimeout(() => {
      const k = marks.find((k) => k.id === m.id);
      if (k) k.leaving = true;
    }, Math.max(0, ms - FADE_MS));
    setTimeout(() => (marks = marks.filter((k) => k.id !== m.id)), ms);
  }

  onMount(() => {
    const unlisten = onMark(add);
    // Marks sent while this window was still loading.
    api.marks().then((list) => list.forEach(add));
    const resize = () => ((width = window.innerWidth), (height = window.innerHeight));
    window.addEventListener("resize", resize);
    return () => {
      unlisten.then((f) => f());
      window.removeEventListener("resize", resize);
    };
  });

  const PAD = 10;

  /** The ring around a rectangle: an ellipse that clears its corners. */
  function ring(m: ShownMark) {
    const cx = m.x + m.width / 2;
    const cy = m.y + m.height / 2;
    const rx = Math.max(m.width / Math.SQRT2 + PAD, 22);
    const ry = Math.max(m.height / Math.SQRT2 + PAD, 22);
    return { cx, cy, rx, ry };
  }

  /** An arrow coming from the side with the most room, ending at the edge. */
  function arrow(m: ShownMark) {
    const cx = m.x + m.width / 2;
    const cy = m.y + m.height / 2;
    let dx = width / 2 - cx;
    let dy = height / 2 - cy;
    const len = Math.hypot(dx, dy) || 1;
    dx /= len;
    dy /= len;
    // Where the ray leaves the rectangle, plus a small gap.
    const tx = dx === 0 ? Infinity : m.width / 2 / Math.abs(dx);
    const ty = dy === 0 ? Infinity : m.height / 2 / Math.abs(dy);
    const edge = Math.min(tx, ty) + 8;
    const ex = cx + dx * edge;
    const ey = cy + dy * edge;
    const sx = ex + dx * 120;
    const sy = ey + dy * 120;
    const head = 16;
    const bx = ex + dx * head;
    const by = ey + dy * head;
    const left = `${bx - dy * head * 0.7},${by + dx * head * 0.7}`;
    const right = `${bx + dy * head * 0.7},${by - dx * head * 0.7}`;
    return { sx, sy, bx, by, tip: `${ex},${ey} ${left} ${right}` };
  }

  /** Where the label goes: under the mark, or above it near the bottom. */
  function labelAt(m: ShownMark) {
    if (m.shape === "arrow") {
      const a = arrow(m);
      return { x: a.sx, y: a.sy + (a.sy > a.by ? 22 : -22) };
    }
    // A box hugs its area; a ring reaches beyond it.
    const r = ring(m);
    const reach = m.shape === "box" ? m.height / 2 + 6 : r.ry;
    const below = r.cy + reach + 24;
    return { x: r.cx, y: below < height - 20 ? below : r.cy - reach - 24 };
  }

  // Geometry of each mark, worked out once per change.
  const drawn = $derived(
    marks.map((m) => ({
      m,
      r: ring(m),
      a: arrow(m),
      cx: m.x + m.width / 2,
      cy: m.y + m.height / 2,
      l: m.label ? labelAt(m) : null,
    })),
  );
</script>

<svg {width} {height} viewBox="0 0 {width} {height}">
  {#each drawn as { m, r, a, cx, cy, l } (m.id)}
    <g class={["mark", { leaving: m.leaving }]}>
      {#if m.shape === "circle"}
        <ellipse class="halo" cx={r.cx} cy={r.cy} rx={r.rx} ry={r.ry} />
        <ellipse class="line draw pulse" cx={r.cx} cy={r.cy} rx={r.rx} ry={r.ry} pathLength="1" />
      {:else if m.shape === "box"}
        <rect class="halo" x={m.x - 6} y={m.y - 6} width={m.width + 12} height={m.height + 12} rx="10" />
        <rect
          class="line draw"
          x={m.x - 6}
          y={m.y - 6}
          width={m.width + 12}
          height={m.height + 12}
          rx="10"
          pathLength="1"
        />
      {:else if m.shape === "arrow"}
        <line class="halo" x1={a.sx} y1={a.sy} x2={a.bx} y2={a.by} />
        <line class="line draw" x1={a.sx} y1={a.sy} x2={a.bx} y2={a.by} pathLength="1" />
        <polygon class="head" points={a.tip} />
      {:else}
        <circle class="ripple" {cx} {cy} r="14" />
        <circle class="ripple late" {cx} {cy} r="14" />
        <circle class="pin" {cx} {cy} r="9" />
      {/if}
      {#if m.label && l}
        <foreignObject x={l.x - 150} y={l.y - 16} width="300" height="32">
          <div class="label"><span>{m.label}</span></div>
        </foreignObject>
      {/if}
    </g>
  {/each}
</svg>

<style>
  :global(html),
  :global(body) {
    background: transparent;
  }
  svg {
    position: fixed;
    inset: 0;
    pointer-events: none;
  }
  .mark {
    transition: opacity 450ms ease;
    animation: appear 220ms ease-out;
  }
  .mark.leaving {
    opacity: 0;
  }
  .halo {
    fill: none;
    stroke: rgba(255, 255, 255, 0.85);
    stroke-width: 9;
    stroke-linecap: round;
  }
  .line {
    fill: none;
    stroke: var(--accent);
    stroke-width: 4;
    stroke-linecap: round;
  }
  .draw {
    stroke-dasharray: 1;
    stroke-dashoffset: 1;
    animation: draw 420ms ease-out forwards;
  }
  .pulse {
    animation:
      draw 420ms ease-out forwards,
      pulse 1.6s ease-in-out 450ms infinite;
  }
  .head {
    fill: var(--accent);
    stroke: rgba(255, 255, 255, 0.85);
    stroke-width: 2;
    stroke-linejoin: round;
  }
  .pin {
    fill: var(--accent);
    stroke: #fff;
    stroke-width: 3;
  }
  .ripple {
    fill: none;
    stroke: var(--accent);
    stroke-width: 3;
    transform-box: fill-box;
    transform-origin: center;
    animation: ripple 1.4s ease-out infinite;
  }
  .ripple.late {
    animation-delay: 0.7s;
  }
  .label {
    display: flex;
    justify-content: center;
  }
  .label span {
    background: var(--accent);
    color: #fff;
    font-weight: 600;
    font-size: 13px;
    padding: 5px 11px;
    border-radius: 999px;
    box-shadow: 0 2px 10px rgba(0, 0, 0, 0.25);
    white-space: nowrap;
  }
  @keyframes draw {
    to {
      stroke-dashoffset: 0;
    }
  }
  @keyframes pulse {
    50% {
      stroke-width: 6;
    }
  }
  @keyframes ripple {
    from {
      transform: scale(0.7);
      opacity: 0.9;
    }
    to {
      transform: scale(2.6);
      opacity: 0;
    }
  }
  @keyframes appear {
    from {
      opacity: 0;
    }
  }
</style>
