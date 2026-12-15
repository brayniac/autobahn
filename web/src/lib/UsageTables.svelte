<script lang="ts">
  import { taskHref } from "./data";
  import { costSummary } from "./format";
  import type { Report, Spend } from "./types/api";

  // The three usage tables shared by /usage and the project page.
  let { report: data }: { report: Report } = $props();

  const cost = (s: Spend) => costSummary(s.cost_usd, s.with_cost, s.records);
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
  Unattributed lead: lead-session windows that overlap no task's lease, or the
  leases of more than one task, so no single task is charged for them.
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
          <th>Task</th><th>Title</th><th class="n">Records</th><th class="n">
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
