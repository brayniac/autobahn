<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import ResearchNav from "../lib/ResearchNav.svelte";
  import ResearchTaskCell from "../lib/ResearchTaskCell.svelte";
  import { projectHref, researchDayHref } from "../lib/data";
  import { formatBytes, isIsoDay, verdictClass } from "../lib/research";
  import type { ResearchPaperDetailData } from "../lib/types/api";

  let { data }: { data: ResearchPaperDetailData } = $props();

  const heading = $derived(data.paper.title || data.paper.id);
  const currentVerdicts = $derived(
    data.verdicts.filter((v) => v.is_current_prompt),
  );
  const historicalVerdicts = $derived(
    data.verdicts.filter((v) => !v.is_current_prompt),
  );
</script>

<svelte:head>
  <title>{data.paper.id} · Paper · Research · autobahn</title>
</svelte:head>

<Layout>
  <ResearchNav current="paper" />

  <p class="period">
    <a href="/research/papers">Back to Papers</a>
    {#if data.paper.arxiv_url !== null}
      <a href={data.paper.arxiv_url} rel="noopener noreferrer">View on arXiv</a>
    {/if}
    {#if data.paper.paper_href !== null}
      <a href={data.paper.paper_href}>Refresh</a>
    {/if}
  </p>

  <h1>
    {heading}
    {#if data.paper.deleted}
      <span class="tag">deleted</span>
    {/if}
  </h1>

  {#if data.paper.authors}
    <p>{data.paper.authors}</p>
  {/if}

  <p class="muted">
    <span>{data.paper.id}</span>
    {#if data.paper.submitted_day !== null && isIsoDay(data.paper.submitted_day)}
      · submitted
      <a href={researchDayHref(data.paper.submitted_day)}>
        {data.paper.submitted_day}
      </a>
    {:else if data.paper.submitted}
      · submitted {data.paper.submitted}
    {/if}
    {#if data.paper.latest_version}
      · latest {data.paper.latest_version}
      {#if data.paper.latest_posted}
        ({data.paper.latest_posted})
      {/if}
    {/if}
    {#if data.paper.datestamp}
      · datestamp {data.paper.datestamp}
    {/if}
    {#if data.paper.harvested_at}
      · harvested {data.paper.harvested_at}
    {/if}
  </p>

  {#if data.paper.categories.length > 0 || data.paper.primary_category}
    <p>
      {#if data.paper.categories.length > 0}
        {#each data.paper.categories as cat, i (`${i}:${cat}`)}
          {#if cat === data.paper.primary_category}
            <strong>{cat}</strong>
          {:else}
            <span class="tag">{cat}</span>
          {/if}
        {/each}
      {:else if data.paper.primary_category}
        <strong>{data.paper.primary_category}</strong>
      {/if}
    </p>
  {/if}

  {#if data.paper.comments}
    <p class="muted">Comments: {data.paper.comments}</p>
  {/if}
  {#if data.paper.license}
    <p class="muted">License: {data.paper.license}</p>
  {/if}

  {#if data.paper.abstract_text}
    <section>
      <h2>Abstract</h2>
      <div class="card">
        <p>{data.paper.abstract_text}</p>
      </div>
    </section>
  {/if}

  <section>
    <h2>Mirror</h2>
    {#if data.mirror.versions.length === 0 && data.mirror.text_status === null}
      <p class="muted">Not mirrored locally.</p>
    {:else}
      <p class="muted">
        {#if data.mirror.versions.length > 0}
          PDF versions:
          {#each data.mirror.versions as mv, i (mv.version)}
            {#if i > 0},
            {/if}v{mv.version} ({formatBytes(mv.size)}, fetched
            {mv.fetched_at})
          {/each}
        {:else}
          No local PDF stored
        {/if}
        {#if data.mirror.text_status !== null}
          · text extraction <span class="tag">{data.mirror.text_status}</span>
        {/if}
      </p>
    {/if}
  </section>

  <section>
    <h2>Verdicts</h2>
    <p class="muted">Current judge model: {data.model}.</p>
    {#if currentVerdicts.length === 0}
      <p class="muted">No current-prompt verdicts recorded for this paper.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Profile</th><th>Verdict</th><th>Matches</th><th>
                Mechanism &amp; reason
              </th><th>Prompt</th><th>Judged</th>
            </tr>
          </thead>
          <tbody>
            {#each currentVerdicts as v, i (`cur:${i}:${v.profile}:${v.model}:${v.prompt}`)}
              <tr>
                <td>
                  {#if v.project !== null}
                    <a href={projectHref(v.project)} title={v.profile}>
                      {v.project}
                    </a>
                    <div class="muted">{v.profile}</div>
                  {:else}
                    <strong>{v.profile}</strong>
                  {/if}
                </td>
                <td>
                  <span class="badge {verdictClass(v.verdict)}">
                    {v.verdict}
                  </span>
                </td>
                <td>
                  {#each v.matches as m, j (`${j}:${m}`)}
                    <span class="tag">{m}</span>
                  {/each}
                </td>
                <td>
                  {#if v.mechanism}
                    <div><strong>{v.mechanism}</strong></div>
                  {/if}
                  {#if v.reason}
                    <div>{v.reason}</div>
                  {/if}
                </td>
                <td>
                  <code>{v.prompt}</code>
                  <div class="muted">{v.secs.toFixed(1)} s</div>
                </td>
                <td class="muted">{v.judged_at}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}

    {#if historicalVerdicts.length > 0}
      <details class="abstract">
        <summary class="muted">
          Historical verdicts ({historicalVerdicts.length})
        </summary>
        <div class="scroll-x">
          <table>
            <thead>
              <tr>
                <th>Profile</th><th>Verdict</th><th>Model &amp; prompt</th><th>
                  Matches
                </th><th>Mechanism &amp; reason</th><th>Judged</th>
              </tr>
            </thead>
            <tbody>
              {#each historicalVerdicts as v, i (`hist:${i}:${v.profile}:${v.model}:${v.prompt}`)}
                <tr>
                  <td>
                    {#if v.project !== null}
                      <a href={projectHref(v.project)} title={v.profile}>
                        {v.project}
                      </a>
                      <div class="muted">{v.profile}</div>
                    {:else}
                      <strong>{v.profile}</strong>
                    {/if}
                  </td>
                  <td>
                    <span class="badge {verdictClass(v.verdict)}">
                      {v.verdict}
                    </span>
                  </td>
                  <td>
                    <div>{v.model}</div>
                    <code class="muted">{v.prompt}</code>
                  </td>
                  <td>
                    {#each v.matches as m, j (`${j}:${m}`)}
                      <span class="tag">{m}</span>
                    {/each}
                  </td>
                  <td>
                    {#if v.mechanism}
                      <div><strong>{v.mechanism}</strong></div>
                    {/if}
                    {#if v.reason}
                      <div>{v.reason}</div>
                    {/if}
                  </td>
                  <td class="muted">{v.judged_at}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      </details>
    {/if}
  </section>

  <section>
    <h2>Posted tasks</h2>
    <p class="muted">
      Flag triage happens in each project's proposed-task inbox.
    </p>
    {#if data.posted.length === 0}
      <p class="muted">No tasks posted for this paper.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Profile</th><th>Kind</th><th>Verdict</th><th>Task</th><th>
                Prompt
              </th><th>Posted</th>
            </tr>
          </thead>
          <tbody>
            {#each data.posted as row, i (`${i}:${row.profile}:${row.task_ref ?? ""}`)}
              <tr>
                <td>
                  {#if row.project !== null}
                    <a href={projectHref(row.project)} title={row.profile}>
                      {row.project}
                    </a>
                    <div class="muted">{row.profile}</div>
                  {:else}
                    <strong>{row.profile}</strong>
                  {/if}
                </td>
                <td><span class="tag">{row.kind}</span></td>
                <td>
                  <span class="badge {verdictClass(row.verdict)}">
                    {row.verdict}
                  </span>
                </td>
                <td>
                  <ResearchTaskCell liveTask={row.live_task} />
                </td>
                <td><code>{row.prompt}</code></td>
                <td class="muted">{row.posted_at}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>

  <section>
    <h2>Feedback</h2>
    {#if data.feedback.length === 0}
      <p class="muted">No feedback recorded for this paper.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Profile</th><th>Answer</th><th>Source</th><th>Reason</th><th>
                Task
              </th><th>Answered</th>
            </tr>
          </thead>
          <tbody>
            {#each data.feedback as fb, i (`${i}:${fb.profile}:${fb.answered_at}`)}
              <tr>
                <td>
                  {#if fb.project !== null}
                    <a href={projectHref(fb.project)} title={fb.profile}>
                      {fb.project}
                    </a>
                    <div class="muted">{fb.profile}</div>
                  {:else}
                    <strong>{fb.profile}</strong>
                  {/if}
                </td>
                <td><span class="tag">{fb.answer}</span></td>
                <td>{fb.source}</td>
                <td>{fb.reason ?? ""}</td>
                <td>
                  <ResearchTaskCell liveTask={fb.live_task} />
                </td>
                <td class="muted">{fb.answered_at}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</Layout>
