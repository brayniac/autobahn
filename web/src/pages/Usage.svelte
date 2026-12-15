<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import UsageChart from "../lib/UsageChart.svelte";
  import UsageTables from "../lib/UsageTables.svelte";
  import Scorecard from "../lib/Scorecard.svelte";
  import { projectHref } from "../lib/data";
  import { costSummary } from "../lib/format";
  import type { Spend, UsageData } from "../lib/types/api";

  let { data }: { data: UsageData } = $props();

  // The periods the page offers; the server clamps any ?days= to 1..=365.
  const OFFERED_DAYS = [7, 30, 90, 365];

  const cost = (s: Spend) => costSummary(s.cost_usd, s.with_cost, s.records);
</script>

<svelte:head>
  <title>Usage · autobahn</title>
</svelte:head>

<Layout>
  <h1>Usage</h1>
  <p class="period">
    Period:
    {#each OFFERED_DAYS as d (d)}
      {#if d === data.days}
        <strong>{d} days</strong>
      {:else}
        <a href="/usage?days={d}">{d} days</a>
      {/if}
    {/each}
    <span class="muted">{data.from} to {data.to} (UTC), today included</span>
  </p>
  <p class="muted">{data.note}</p>
  <p class="muted">{data.not_covered}</p>

  <section>
    <h2>By project</h2>
    {#if data.projects.length > 0}
      <UsageChart
        report={data}
        kind="projects"
        label="Notional cost by project and kind"
      />
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Project</th><th class="n">Worker attempts</th><th class="n">
                Reviews
              </th><th class="n">Lead sessions</th><th class="n">
                Unattributed lead
              </th><th class="n">Tokens</th><th class="n">Total (USD)</th>
            </tr>
          </thead>
          <tbody>
            {#each data.projects as p (p.key)}
              <tr>
                <td><a href={projectHref(p.key)}>{p.key}</a> {p.name}</td>
                <td class="n">{cost(p.attempts)}</td>
                <td class="n">{cost(p.reviews)}</td>
                <td class="n">{cost(p.lead)}</td>
                <td class="n">{cost(p.lead_unattributed)}</td>
                <td class="n">{p.total.tokens}</td>
                <td class="n">{cost(p.total)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      <p class="muted">
        Costs in USD, notional. Unattributed lead is part of lead sessions.
      </p>
    {:else}
      <p class="muted">No projects.</p>
    {/if}
  </section>

  <section>
    <h2>Per day</h2>
    <UsageChart
      report={data}
      kind="daily"
      label="Notional cost per day by kind"
    />
  </section>

  <section>
    <h2>Breakdown</h2>
    <UsageTables report={data} />
  </section>

  <section>
    <h2>Model scorecard</h2>
    <Scorecard scorecard={data.scorecard} />
  </section>

  <p class="muted">
    Data as JSON: <a href="/usage.json?days={data.days}">
      /usage.json?days={data.days}
    </a>.
  </p>
</Layout>
