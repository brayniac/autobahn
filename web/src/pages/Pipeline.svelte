<script lang="ts">
  // `/pipeline` (docs/pipeline.md section 4): every project's stage counts
  // in one table, the columns of the project pipeline's Waiting band and
  // strip, and under each project the tasks of the stages that need
  // attention. A count links to the project's pipeline at `?stage=`.
  import Layout from "../lib/Layout.svelte";
  import { taskHref } from "../lib/data";
  import type { FleetPipelineData } from "../lib/types/api";

  let { data }: { data: FleetPipelineData } = $props();

  // The project column, the stage columns and the done column.
  const span = $derived(data.stages.length + 2);
</script>

<Layout>
  <h1>Pipeline</h1>
  <p class="muted period">
    Done in the last {data.done_days} days. Period:
    {#each data.period_links as p (p.days)}
      {#if p.current}
        <strong>{p.days} days</strong>
      {:else}
        <a href={p.href}>{p.days} days</a>
      {/if}
    {/each}
  </p>

  {#if data.projects.length === 0}
    <p class="muted">No projects.</p>
  {:else}
    <div class="scroll-x">
      <table class="fleet-pipeline">
        <thead>
          <tr>
            <th>Project</th>
            {#each data.stages as s (s.stage)}
              <th class="n stage-{s.stage}">{s.title}</th>
            {/each}
            <th class="n">Done</th>
          </tr>
        </thead>
        <tbody>
          {#each data.projects as r (r.key)}
            <tr class="project" class:inactive={r.inactive}>
              <td>
                <a href={r.href}>{r.key}</a>
                {r.name}
                {#if r.inactive}<span class="muted">({r.status})</span>{/if}
              </td>
              {#each r.counts as c (c.stage)}
                <td class="n stage-{c.stage}">
                  {#if c.count > 0}<a href={c.href}>{c.count}</a>{:else}0{/if}
                </td>
              {/each}
              <td class="n">{r.done}</td>
            </tr>
            {#if r.attention.length > 0 || r.needs_conversion > 0}
              <tr class="attention">
                <td colspan={span}>
                  {#each r.attention as g (g.stage)}
                    <div class="stage-group stage-{g.stage}">
                      <h4><a href={g.href}>{g.title} ({g.count})</a></h4>
                      <ul class="stage-rows">
                        {#each g.rows as t (t.reference)}
                          <li>
                            {#if t.stage !== g.stage}
                              <span class="tag stage">{t.stage}</span>
                            {/if}
                            <a class="ref" href={taskHref(t.reference)}>
                              {t.reference}
                            </a>
                            {t.title}
                            {#if t.detail !== ""}
                              <span class="muted">· {t.detail}</span>
                            {/if}
                            {#if t.question !== null}
                              <a href={t.question.href}>
                                {t.question.kind === "action"
                                  ? "Done or decline"
                                  : "answer"}
                              </a>
                            {/if}
                          </li>
                        {/each}
                      </ul>
                      {#if g.more !== null}
                        <a href={g.more.href}>+{g.more.count} more</a>
                      {/if}
                    </div>
                  {/each}
                  {#if r.needs_conversion > 0}
                    <p class="muted needs-conversion">
                      {r.needs_conversion} needs-owner {r.needs_conversion === 1
                        ? "task"
                        : "tasks"} without a question: needs conversion by the lead
                    </p>
                  {/if}
                </td>
              </tr>
            {/if}
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</Layout>
