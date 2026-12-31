<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import Heatmap from "../lib/Heatmap.svelte";
  import UsageChart from "../lib/UsageChart.svelte";
  import UsageTables from "../lib/UsageTables.svelte";
  import Scorecard from "../lib/Scorecard.svelte";
  import { projectHref } from "../lib/data";
  import { costOnly, coverage } from "../lib/format";
  import type { Spend, UsageData } from "../lib/types/api";

  let {
    data,
    navigate = (url: string) => window.location.assign(url),
  }: {
    data: UsageData;
    navigate?: (url: string) => void;
  } = $props();

  // The CSP's `form-action 'none'` blocks a plain GET submit, so the form
  // navigates itself, as the research pages' filter forms do.
  function handleSubmit(event: SubmitEvent) {
    event.preventDefault();
    const fd = new FormData(event.currentTarget as HTMLFormElement);
    const raw = fd.get("project");
    const project = typeof raw === "string" ? raw.trim() : "";
    navigate(
      project === ""
        ? `/usage?days=${data.days}`
        : `/usage?project=${encodeURIComponent(project)}&days=${data.days}`,
    );
  }

  // A By-project cell shows the dollar value; its coverage goes in the title
  // (§4.7 item 3 of docs/web-ui-redesign.md).
  const cost = (s: Spend) => costOnly(s.cost_usd);
</script>

<svelte:head>
  <title>Usage · autobahn</title>
</svelte:head>

<Layout>
  <h1>Usage</h1>
  <!-- Every note on how the page's figures are counted, once, closed by
       default (layout rule L3, docs/web-ui-redesign.md). -->
  <details class="method">
    <summary>How these numbers are counted</summary>
    <p class="muted">{data.note}</p>
    <p class="muted">{data.not_covered}</p>
    <p class="muted">
      Costs are in USD. Unattributed lead is part of lead sessions: the
      lead-session windows that overlap no task's lease, or the leases of more
      than one task, so no single task is charged for them. A task's spend is
      its attempts, the reviews of them and the lead-session windows attributed
      to it.
    </p>
    <p class="muted">
      * Where only some records have a recorded cost, the cost counts those
      records alone, and its hover text gives records with a recorded cost / all
      records. In By kind and By model and worker, such a cost is followed by
      the same two counts in brackets: 4.00 (1/2) is 4.00 USD from 1 of 2
      records.
    </p>
    <p class="muted">
      Heatmaps: each square is one UTC day over the last 365 days. Activity:
      events recorded about the project, its tasks or its docs. Completed:
      events that moved a task to done (complete_task, release_task or
      update_task). Spend: attempts, reviews and lead windows on the day they
      were recorded (a lead window on the day of its last message).
    </p>
    <p class="muted">
      Scorecard: a row marked "few" has under {data.scorecard.min_tasks} tasks.
      {data.scorecard.note}
    </p>
  </details>

  <form class="filters" onsubmit={handleSubmit}>
    <label>
      Project
      <select name="project">
        <option value="" selected={data.project_filter === null}>All</option>
        {#each data.project_keys as k (k)}
          <option value={k} selected={data.project_filter === k}>{k}</option>
        {/each}
      </select>
    </label>
    <button type="submit">Show</button>
    {#if data.project_filter !== null}
      <a class="clear" href={data.project_clear_href}>
        project: {data.project_filter} ✕
      </a>
    {/if}
  </form>
  {#if data.project_note !== null}
    <p class="muted project-note">
      {data.project_note}; <a href={data.project_clear_href}>every project</a>.
    </p>
  {/if}

  <p class="period">
    Period:
    {#each data.period_links as p (p.days)}
      {#if p.current}
        <strong>{p.days} days</strong>
      {:else}
        <a href={p.href}>{p.days} days</a>
      {/if}
    {/each}
    <span class="muted">{data.from} to {data.to} (UTC), today included</span>
  </p>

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
              <th>Project</th><th class="n">Worker attempts*</th><th class="n">
                Reviews*
              </th><th class="n">Lead sessions*</th><th class="n">
                Unattributed lead*
              </th><th class="n">Tokens</th><th class="n">Total (USD)*</th>
            </tr>
          </thead>
          <tbody>
            {#each data.projects as p (p.key)}
              <tr>
                <td><a href={projectHref(p.key)}>{p.key}</a> {p.name}</td>
                <td class="n" title={coverage(p.attempts)}>
                  {cost(p.attempts)}
                </td>
                <td class="n" title={coverage(p.reviews)}>{cost(p.reviews)}</td>
                <td class="n" title={coverage(p.lead)}>{cost(p.lead)}</td>
                <td class="n" title={coverage(p.lead_unattributed)}>
                  {cost(p.lead_unattributed)}
                </td>
                <td class="n">{p.total.tokens}</td>
                <td class="n" title={coverage(p.total)}>{cost(p.total)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {:else}
      <p class="muted">None.</p>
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
    <h2>Activity, completions and spend</h2>
    <Heatmap data={data.heatmaps} />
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
    Data as JSON: <a href={data.json_href}>{data.json_href}</a>.
  </p>
</Layout>
