<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import UsageChart from "../lib/UsageChart.svelte";
  import { projectHref, taskHref } from "../lib/data";
  import { usd } from "../lib/format";
  import type { Report, Spend } from "../lib/types/api";

  let { data }: { data: Report } = $props();

  // The periods the page offers; the server clamps any ?days= to 1..=365.
  const OFFERED_DAYS = [7, 30, 90, 365];

  const cost = (s: Spend) => usd(s.cost_usd);
  const withoutUsage = (s: Spend) => s.records - s.with_usage;
  const KIND_LABEL = {
    attempt: "worker attempts",
    review: "reviews",
    lead: "lead sessions",
  };

  const kindRows = $derived([
    { label: "Worker attempts", spend: data.kinds.attempts },
    { label: "Reviews", spend: data.kinds.reviews },
    { label: "Lead sessions", spend: data.kinds.lead },
    {
      label: "of which unattributed lead",
      spend: data.kinds.lead_unattributed,
    },
    { label: "Total", spend: data.kinds.total },
  ]);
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
    <h3>By kind</h3>
    <div class="scroll-x">
      <table>
        <thead>
          <tr>
            <th>Kind</th><th class="n">Records</th><th class="n">
              Without usage
            </th><th class="n">Input</th><th class="n">Output</th><th class="n">
              Cache read
            </th><th class="n">Cache write</th><th class="n">Tokens</th><th
              class="n"
            >
              Cost (USD)
            </th>
          </tr>
        </thead>
        <tbody>
          {#each kindRows as k (k.label)}
            <tr>
              <td>{k.label}</td>
              <td class="n">{k.spend.records}</td>
              <td class="n">{withoutUsage(k.spend)}</td>
              <td class="n">{k.spend.input_tokens}</td>
              <td class="n">{k.spend.output_tokens}</td>
              <td class="n">{k.spend.cache_read_tokens}</td>
              <td class="n">{k.spend.cache_write_tokens}</td>
              <td class="n">{k.spend.tokens}</td>
              <td class="n">{cost(k.spend)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    <p class="muted">
      Unattributed lead: lead-session windows that overlap no task's lease, or
      the leases of more than one task, so no single task is charged for them.
    </p>

    <h3>By model and worker</h3>
    {#if data.by_model.length === 0}
      <p class="muted">No usage in this period.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Kind</th><th>Worker</th><th>Model</th><th class="n">
                Records
              </th><th class="n">Tokens</th><th class="n">Cost (USD)</th>
            </tr>
          </thead>
          <tbody>
            {#each data.by_model as m, n (n)}
              <tr>
                <td>{KIND_LABEL[m.kind]}</td>
                <td>
                  {#if m.worker !== null}{m.worker}{:else}<span class="muted">
                      -
                    </span>{/if}
                </td>
                <td>
                  {#if m.model !== null}{m.model}{:else}<span class="muted">
                      unknown
                    </span>{/if}
                </td>
                <td class="n">{m.records}</td>
                <td class="n">{m.tokens}</td>
                <td class="n">{cost(m)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}

    <h3>Top tasks by spend</h3>
    {#if data.top_tasks.length === 0}
      <p class="muted">No task has usage in this period.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Task</th><th>Title</th><th class="n">Records</th><th
                class="n"
              >
                Tokens
              </th><th class="n">Cost (USD)</th>
            </tr>
          </thead>
          <tbody>
            {#each data.top_tasks as t (t.task)}
              <tr>
                <td><a href={taskHref(t.task)}>{t.task}</a></td>
                <td>{t.title}</td>
                <td class="n">{t.records}</td>
                <td class="n">{t.tokens}</td>
                <td class="n">{cost(t)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      <p class="muted">
        A task's spend is its attempts, the reviews of them and the lead-session
        windows attributed to it.
      </p>
    {/if}
  </section>

  <p class="muted">
    Data as JSON: <a href="/usage.json?days={data.days}">
      /usage.json?days={data.days}
    </a>.
  </p>
</Layout>
