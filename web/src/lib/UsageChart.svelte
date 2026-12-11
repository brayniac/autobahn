<script lang="ts">
  import {
    BarController,
    BarElement,
    CategoryScale,
    Chart,
    Legend,
    LinearScale,
    LineController,
    LineElement,
    PointElement,
    Tooltip,
  } from "chart.js";
  import { dailyConfig, palette, projectsConfig } from "./usageChart";
  import type { Report } from "./types/api";

  // Only the parts these two charts use are registered.
  Chart.register(
    BarController,
    BarElement,
    CategoryScale,
    Legend,
    LinearScale,
    LineController,
    LineElement,
    PointElement,
    Tooltip,
  );

  let {
    report,
    kind,
    label,
  }: { report: Report; kind: "daily" | "projects"; label: string } = $props();

  let canvas: HTMLCanvasElement;

  // The colours are read from the theme's variables each time the chart is
  // drawn, and it is destroyed and drawn again when the colour scheme
  // changes. Axis text and grid lines take the theme's colours through
  // Chart.defaults.
  function draw(): Chart {
    const c = palette();
    Chart.defaults.color = c.text;
    Chart.defaults.borderColor = c.grid;
    return new Chart(
      canvas,
      kind === "daily" ? dailyConfig(report, c) : projectsConfig(report, c),
    );
  }

  $effect(() => {
    let chart = draw();
    const dark = window.matchMedia("(prefers-color-scheme: dark)");
    const redraw = () => {
      chart.destroy();
      chart = draw();
    };
    dark.addEventListener("change", redraw);
    return () => {
      dark.removeEventListener("change", redraw);
      chart.destroy();
    };
  });
</script>

<div class="chart"><canvas bind:this={canvas} aria-label={label}></canvas></div>
