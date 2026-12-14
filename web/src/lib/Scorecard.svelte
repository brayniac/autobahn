<script lang="ts">
  import { duration, num, rate, usd } from "./format";
  import type { Scorecard, ScorecardRow } from "./types/api";

  let { scorecard }: { scorecard: Scorecard } = $props();

  const kind = (r: ScorecardRow) =>
    r.kind_source === "workstream" ? `${r.kind} (workstream)` : r.kind;
  // The sample beside a per-accepted-task figure: the accepted tasks, and how
  // many attempts had the figure when some did not.
  const sample = (r: ScorecardRow, withFigure: number) =>
    withFigure < r.attempts
      ? `n=${r.ever_accepted}, ${withFigure}/${r.attempts} attempts counted`
      : `n=${r.ever_accepted}`;
</script>

<p class="muted">{scorecard.note}</p>
<p class="muted">
  {scorecard.reviewed_attempts} reviewed attempts counted; {scorecard.unreviewed_attempts}
  unreviewed left out. Rows marked "few" have under {scorecard.min_tasks} tasks.
</p>

{#if scorecard.rows.length === 0}
  <p class="muted">No attempts in this period.</p>
{:else}
  <div class="scroll-x">
    <table>
      <thead>
        <tr>
          <th>Kind</th><th>Worker</th><th>Model</th><th class="n">Tasks</th><th
            class="n"
          >
            First attempt accepted
          </th><th class="n">Ever accepted</th><th class="n">
            Attempts to accept
          </th><th class="n">Median run</th><th class="n">p90 run</th><th
            class="n"
          >
            Tokens per accepted task
          </th><th class="n">USD per accepted task</th><th class="n">
            Unreviewed
          </th><th>First seen</th><th>Last seen</th>
        </tr>
      </thead>
      <tbody>
        {#each scorecard.rows as r, n (n)}
          <tr class={{ muted: r.small_sample }}>
            <td>{kind(r)}</td>
            <td>{r.worker ?? "-"}</td>
            <td>{r.model ?? "unknown"}</td>
            <td class="n">
              {r.tasks}
              {#if r.small_sample}<span class="tag">few</span>{/if}
            </td>
            <td class="n">{rate(r.first_accepted, r.tasks)}</td>
            <td class="n">{rate(r.ever_accepted, r.tasks)}</td>
            <td class="n">
              {r.mean_attempts_to_accept === null
                ? "-"
                : `${r.mean_attempts_to_accept.toFixed(1)} (n=${r.ever_accepted})`}
            </td>
            <td class="n">
              {r.median_ms === null
                ? "-"
                : `${duration(r.median_ms)} (n=${r.timed_attempts})`}
            </td>
            <td class="n">
              {r.p90_ms === null
                ? "-"
                : `${duration(r.p90_ms)} (n=${r.timed_attempts})`}
            </td>
            <td class="n">
              {r.tokens_per_accepted_task === null
                ? "-"
                : `${num(Math.round(r.tokens_per_accepted_task))} (${sample(r, r.attempts_with_tokens)})`}
            </td>
            <td class="n">
              {r.cost_per_accepted_task_usd === null
                ? "-"
                : `${usd(r.cost_per_accepted_task_usd)} (${sample(r, r.attempts_with_cost)})`}
            </td>
            <td class="n">{r.unreviewed}</td>
            <td>{r.first_seen}</td>
            <td>{r.last_seen}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
{/if}
