<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import ResearchNav from "../lib/ResearchNav.svelte";
  import ResearchTaskCell from "../lib/ResearchTaskCell.svelte";
  import { projectHref, researchDayHref } from "../lib/data";
  import { num } from "../lib/format";
  import { activityLine, harvestText, verdictClass } from "../lib/research";
  import type { ResearchDayData } from "../lib/types/api";

  let { data }: { data: ResearchDayData } = $props();
</script>

<svelte:head>
  <title>{data.day} · Research · autobahn</title>
</svelte:head>

<Layout>
  <ResearchNav current="day" />

  <p class="period">
    <a href="/research">Back to Research</a>
    {#if data.prev_day !== null}
      <a href={researchDayHref(data.prev_day)}>← {data.prev_day}</a>
    {/if}
    {#if data.next_day !== null}
      <a href={researchDayHref(data.next_day)}>{data.next_day} →</a>
    {/if}
    <a href={researchDayHref(data.day)}>Refresh</a>
  </p>

  <h1>{data.day}</h1>
  <p>{activityLine(data.activity)}</p>
  <p class="muted">
    {num(data.day_summary.papers)} papers; judged
    {num(data.day_summary.judged_pairs)} of
    {num(data.day_summary.expected_pairs)} pairs;
    {num(data.day_summary.strong)} strong, {num(data.day_summary.weak)} weak;
    {harvestText(data.day_summary)}. Model {data.model}; {data.profiles_count}
    profiles.
  </p>

  {#if data.groups.length === 0}
    <p class="muted">No flags for {data.day}.</p>
  {:else}
    {#each data.groups as g (g.profile)}
      <section>
        <h2>
          {#if g.project !== null}
            <a href={projectHref(g.project)}>{g.project}</a>
            <span class="muted">({g.profile})</span>
          {:else}
            {g.profile}
          {/if}
          <span class="muted">· {g.flags.length}</span>
        </h2>
        <div class="scroll-x">
          <table>
            <thead>
              <tr>
                <th>Verdict</th><th>Paper</th><th>Matches</th><th>
                  Summary
                </th><th>Task</th><th>Feedback</th>
              </tr>
            </thead>
            <tbody>
              {#each g.flags as f (`${f.paper_id}:${f.profile}`)}
                <tr>
                  <td>
                    <span class="badge {verdictClass(f.verdict)}">
                      {f.verdict}
                    </span>
                  </td>
                  <td>
                    {#if f.paper_href !== null}
                      <a href={f.paper_href}>{f.title}</a>
                    {:else}
                      {f.title}
                    {/if}
                    <div class="muted">
                      {f.paper_id}{#if f.arxiv_url !== null}
                        ·
                        <a href={f.arxiv_url} rel="noopener noreferrer">
                          arXiv
                        </a>
                      {/if}
                    </div>
                  </td>
                  <td>
                    {#each f.matches as m, i (`${i}:${m}`)}
                      <span class="tag">{m}</span>
                    {/each}
                  </td>
                  <td>{f.summary}</td>
                  <td>
                    <ResearchTaskCell
                      liveTask={f.live_task}
                      taskStatus={f.task_status}
                    />
                  </td>
                  <td>
                    {#if f.feedback !== null}
                      <span class="tag">{f.feedback.answer}</span>
                      <span class="muted">{f.feedback.source}</span>
                      {#if f.feedback.reason}
                        <div class="muted">{f.feedback.reason}</div>
                      {/if}
                    {/if}
                  </td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      </section>
    {/each}
  {/if}
</Layout>
