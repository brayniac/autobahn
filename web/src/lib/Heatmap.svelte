<script lang="ts">
  import { SIZE, STEPS, STEP, grid } from "./heatmap";
  import { num, usd } from "./format";
  import type { HeatDay, Heatmaps } from "./types/api";

  let { data }: { data: Heatmaps } = $props();

  interface View {
    title: string;
    metric: (d: HeatDay) => number;
    fmt: (v: number) => string;
  }
  const events: View = {
    title: "Events",
    metric: (d) => d.events,
    fmt: (v) => `${num(v)} events`,
  };
  const completed: View = {
    title: "Tasks completed",
    metric: (d) => d.completed,
    fmt: (v) => `${num(v)} completed`,
  };
  const spend = {
    cost: {
      label: "Notional cost",
      view: {
        title: "Notional cost",
        metric: (d) => d.cost_usd,
        fmt: (v) => "$" + usd(v),
      } as View,
    },
    tokens: {
      label: "Total tokens",
      view: {
        title: "Tokens",
        metric: (d) => d.tokens,
        fmt: (v) => `${num(v)} tokens`,
      } as View,
    },
  };
  type SpendKind = keyof typeof spend;
  let shown = $state<SpendKind>("cost");
</script>

{#snippet calendar(view: View)}
  {@const g = grid(data.from, data.to, data.days, view.metric)}
  {@const summary = `${view.title}: ${view.fmt(g.total)}`}
  <div>
    <svg width={g.width} height={g.height} role="img">
      <title>{summary} over {g.active} active days</title>
      {#each g.weekdays as w (w.text)}
        <text x={w.x} y={w.y}>{w.text}</text>
      {/each}
      {#each g.months as m (m.x)}
        <text x={m.x} y={m.y}>{m.text}</text>
      {/each}
      {#each g.cells as c (c.day)}
        <rect
          x={c.x}
          y={c.y}
          width={SIZE}
          height={SIZE}
          rx="2"
          class="l{c.level}"
        >
          <title>{c.day}: {view.fmt(c.value)}</title>
        </rect>
      {/each}
      <text x={g.legend.lessX} y={g.legend.y + SIZE - 1}>Less</text>
      {#each STEPS as i (i)}
        <rect
          x={g.legend.squaresX + i * STEP}
          y={g.legend.y}
          width={SIZE}
          height={SIZE}
          rx="2"
          class="l{i}"
        />
      {/each}
      <text x={g.legend.moreX} y={g.legend.y + SIZE - 1}>More</text>
    </svg>
    <div class="muted">
      {summary} in total, {g.active} active days{g.max > 0
        ? `, busiest day ${view.fmt(g.max)}`
        : ""}
    </div>
  </div>
{/snippet}

<div class="heatmaps">
  <div class="heatmap">
    <h3>Activity</h3>
    {@render calendar(events)}
  </div>
  <div class="heatmap">
    <h3>Completed</h3>
    {@render calendar(completed)}
  </div>
  <div class="heatmap">
    <h3>Spend</h3>
    <div class="toggle">
      {#each Object.entries(spend) as [kind, s] (kind)}
        <button
          type="button"
          aria-pressed={shown === kind}
          onclick={() => (shown = kind as SpendKind)}
        >
          {s.label}
        </button>
      {/each}
    </div>
    {@render calendar(spend[shown].view)}
  </div>
</div>
