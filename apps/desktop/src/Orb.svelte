<script lang="ts">
  type Mood = "idle" | "hearing" | "working" | "paused" | "trouble";
  let { mood, level = 0 }: { mood: Mood; level?: number } = $props();
</script>

{#snippet petals()}
  {#each [0, 60, 120, 180, 240, 300] as a (a)}
    <circle cx="50" cy="28" r="18.5" transform="rotate({a} 50 50)" />
  {/each}
  <circle cx="50" cy="50" r="26" />
{/snippet}

<span class={["orb", mood]} style:--level={Math.min(1, level * 12)} aria-hidden="true">
  <svg viewBox="0 0 100 100">
    <defs>
      <radialGradient id="body" cx="38%" cy="26%" r="80%">
        <stop offset="0" stop-color="#a5e3ff" />
        <stop offset="0.45" stop-color="#3fa4ff" />
        <stop offset="1" stop-color="#1b4fe0" />
      </radialGradient>
      <filter id="soft" x="-40%" y="-40%" width="180%" height="180%"><feGaussianBlur stdDeviation="7" /></filter>
      <clipPath id="edge">{@render petals()}</clipPath>
    </defs>
    <g class="turn">
      <g class="rim">{@render petals()}</g>
    </g>
    <g class="turn">
      <g clip-path="url(#edge)">
        <rect width="100" height="100" fill="url(#body)" />
        <g filter="url(#soft)" class="light">
          <circle cx="30" cy="32" r="15" fill="#c4f1ff" opacity="0.9" />
          <circle cx="70" cy="70" r="18" fill="#2f49f5" opacity="0.75" />
        </g>
      </g>
    </g>
    <!-- A paper plane: GlideAct's mark. -->
    <path class="mark" d="M35 51 L67 35 L56 67 L49 55 Z M49 55 L67 35" />
  </svg>
</span>

<style>
  .orb {
    display: block;
    width: 46px;
    height: 46px;
    transform: scale(calc(1 + var(--level) * 0.16));
    transition: transform 90ms ease-out, filter 300ms;
    filter: drop-shadow(0 2px 6px rgba(20, 70, 200, 0.35));
  }
  svg {
    display: block;
    width: 100%;
    height: 100%;
    overflow: visible;
    animation: breathe 4s ease-in-out infinite;
  }
  .rim {
    fill: #fff;
    stroke: #fff;
    stroke-width: 5;
    opacity: 0.85;
  }
  .turn {
    transform-origin: 50px 50px;
    animation: turn 24s linear infinite;
  }
  .light {
    transform-origin: 50px 50px;
    animation: turn 7s linear infinite reverse;
  }
  .mark {
    fill: #0b2a6b;
    stroke: #0b2a6b;
    stroke-width: 3;
    stroke-linejoin: round;
  }
  .working .turn {
    animation-duration: 5s;
  }
  .working .light {
    animation-duration: 2.2s;
  }
  .paused,
  .trouble {
    filter: grayscale(0.85) opacity(0.85);
  }
  .paused .turn,
  .paused .light,
  .trouble .turn,
  .trouble .light {
    animation-play-state: paused;
  }
  @keyframes turn {
    to {
      transform: rotate(360deg);
    }
  }
  @keyframes breathe {
    50% {
      transform: scale(1.045);
    }
  }
  @media (prefers-reduced-motion: reduce) {
    svg,
    .turn,
    .light {
      animation: none;
    }
  }
</style>
