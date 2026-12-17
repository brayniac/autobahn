<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import ResearchNav from "../lib/ResearchNav.svelte";
  import ResearchTaskCell from "../lib/ResearchTaskCell.svelte";
  import { projectHref, researchDayHref } from "../lib/data";
  import { num } from "../lib/format";
  import { SIZE, STEP, STEPS, grid } from "../lib/heatmap";
  import {
    SORT_COLUMNS,
    activityLine,
    dayTooltip,
    formatBytes,
    formatRunProgress,
    formatUtc,
    fromQuery,
    nextSortOrder,
    overviewHref,
    projectFilterOptions,
    runStatusClass,
    verdictClass,
    type SortColumn,
  } from "../lib/research";
  import type {
    ResearchDayCell,
    ResearchOverviewData,
    ResearchRunRow,
    ResearchRunSlot,
  } from "../lib/types/api";

  let {
    data,
    navigate = (url: string) => window.location.assign(url),
  }: {
    data: ResearchOverviewData;
    navigate?: (url: string) => void;
  } = $props();

  const dayByKey = $derived(new Map(data.days.map((d) => [d.day, d])));

  const projectOptions = $derived(
    projectFilterOptions(data.profiles, data.query.project),
  );

  const refreshHref = $derived(overviewHref(fromQuery(data.query)));
  const clearHref = $derived(
    overviewHref({
      weeks: data.query.weeks,
      until: data.query.until,
      page_size: data.query.page_size,
    }),
  );

  const rowStart = $derived((data.flags.page - 1) * data.flags.page_size);

  function sortHref(col: SortColumn): string {
    return overviewHref({
      ...fromQuery(data.query),
      sort: col,
      order: nextSortOrder(col, data.flags.sort, data.flags.order),
      page: 1,
    });
  }

  function pageHref(targetPage: number): string {
    return overviewHref({
      ...fromQuery(data.query),
      page: targetPage,
    });
  }

  function handleSubmit(event: SubmitEvent) {
    event.preventDefault();
    const form = event.currentTarget as HTMLFormElement;
    const fd = new FormData(form);
    const val = (name: string) => {
      const raw = fd.get(name);
      return typeof raw === "string" && raw.trim() !== "" ? raw.trim() : null;
    };
    const target = overviewHref({
      weeks: data.query.weeks,
      until: data.query.until,
      project: val("project"),
      verdict: val("verdict"),
      task: val("task"),
      q: val("q"),
      sort: data.query.sort,
      order: data.query.order,
      page: 1,
      page_size: data.query.page_size,
    });
    navigate(target);
  }

  interface ResearchHeatmapSpec {
    title: string;
    unit: string;
    metric: (d: ResearchDayCell) => number;
  }

  const papersMap: ResearchHeatmapSpec = {
    title: "Papers per submission day",
    unit: "papers",
    metric: (d) => d.papers,
  };
  const flagsMap: ResearchHeatmapSpec = {
    title: "Flags (strong and weak) per day",
    unit: "flags",
    metric: (d) => d.strong + d.weak,
  };
</script>

{#snippet researchCalendar(spec: ResearchHeatmapSpec)}
  {@const g = grid(data.window.from, data.window.until, data.days, spec.metric)}
  <div class="heatmap">
    <h3>{spec.title}</h3>
    <svg width={g.width} height={g.height} role="img">
      <title>
        {spec.title}: {num(g.total)}
        {spec.unit} over {g.active} active days
      </title>
      {#each g.weekdays as w (w.text)}
        <text x={w.x} y={w.y}>{w.text}</text>
      {/each}
      {#each g.months as m (m.x)}
        <text x={m.x} y={m.y}>{m.text}</text>
      {/each}
      {#each g.cells as c (c.day)}
        <a href={researchDayHref(c.day)}>
          <rect
            x={c.x}
            y={c.y}
            width={SIZE}
            height={SIZE}
            rx="2"
            class="l{c.level}"
          >
            <title>{dayTooltip(c.day, dayByKey.get(c.day))}</title>
          </rect>
        </a>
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
      {num(g.total)}
      {spec.unit} from {data.window.from} to {data.window.until}, on {g.active}
      active days{#if g.busiestDay !== null}; busiest day
        <a href={researchDayHref(g.busiestDay)}>{g.busiestDay}</a>
        with {num(g.max)}{/if}.
    </div>
  </div>
{/snippet}

{#snippet runSummary(row: ResearchRunRow)}
  <span class="badge {runStatusClass(row.status)}">{row.status}</span>
  {#if row.done !== null || row.total !== null}
    <span> {formatRunProgress(row.done, row.total)}</span>
  {/if}
  <span class="muted">
    · started {formatUtc(row.started_at)}{#if row.finished_at !== null},
      finished {formatUtc(row.finished_at)}{:else}, updated {formatUtc(
        row.updated_at,
      )}{/if}
  </span>
  {#if row.url !== null}
    <span> · <code>{row.url}</code></span>
  {/if}
{/snippet}

{#snippet runSlotRow(label: string, slot: ResearchRunSlot)}
  <tr>
    <td><strong>{label}</strong></td>
    <td>
      {#if slot.current !== null}
        <div>
          <strong>Current:</strong>
          {@render runSummary(slot.current)}
        </div>
      {/if}
      {#if slot.last !== null}
        <div>
          {#if slot.current !== null}<strong>Last:</strong>
          {/if}
          {@render runSummary(slot.last)}
        </div>
      {/if}
      {#if slot.current === null && slot.last === null}
        <span class="muted">No {label.toLowerCase()} runs recorded yet.</span>
      {/if}
    </td>
  </tr>
{/snippet}

<svelte:head>
  <title>Research · autobahn</title>
</svelte:head>

<Layout>
  <ResearchNav current="overview" />

  <h1>Research</h1>
  <p>{activityLine(data.activity)}</p>
  <p class="muted">
    Model {data.model}; {data.profiles.length} profiles.
    {#if data.posting.rule}{data.posting.rule}{/if}
    {#if data.generated_at}
      Generated {data.generated_at}.
    {/if}
    <a href={refreshHref}>Refresh</a>
  </p>

  <section>
    <h2>Volume</h2>
    <div class="scroll-x">
      <table>
        <thead>
          <tr>
            <th>Window</th><th class="n">Papers</th><th class="n">Flags</th><th
              class="n"
            >
              Strong
            </th><th class="n">Weak</th><th class="n">With task</th>
          </tr>
        </thead>
        <tbody>
          <tr>
            <td>Last 7 days</td>
            <td class="n">{num(data.totals.days_7.papers)}</td>
            <td class="n">
              {num(data.totals.days_7.strong + data.totals.days_7.weak)}
            </td>
            <td class="n">{num(data.totals.days_7.strong)}</td>
            <td class="n">{num(data.totals.days_7.weak)}</td>
            <td class="n">{num(data.totals.days_7.tasks)}</td>
          </tr>
          <tr>
            <td>Last 30 days</td>
            <td class="n">{num(data.totals.days_30.papers)}</td>
            <td class="n">
              {num(data.totals.days_30.strong + data.totals.days_30.weak)}
            </td>
            <td class="n">{num(data.totals.days_30.strong)}</td>
            <td class="n">{num(data.totals.days_30.weak)}</td>
            <td class="n">{num(data.totals.days_30.tasks)}</td>
          </tr>
          <tr>
            <td>All time</td>
            <td class="n">{num(data.totals.all_time.papers_stored)}</td>
            <td class="n">
              {num(data.totals.all_time.strong + data.totals.all_time.weak)}
            </td>
            <td class="n">{num(data.totals.all_time.strong)}</td>
            <td class="n">{num(data.totals.all_time.weak)}</td>
            <td class="n">{num(data.totals.all_time.tasks)}</td>
          </tr>
        </tbody>
      </table>
    </div>
    <p class="muted">
      Days are v1 submission days (UTC) ending on {data.window.until}. 7-day,
      30-day, and heatmap counts cover judgeable papers; all time counts every
      stored row.
    </p>
    <div class="heatmaps">
      {@render researchCalendar(papersMap)}
      {@render researchCalendar(flagsMap)}
    </div>
  </section>

  <section>
    <h2>Runs &amp; Mirror</h2>
    {#if data.runs === null}
      <p class="muted">{data.runs_note ?? "Run status is unavailable."}</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Component</th>
              <th>Status</th>
            </tr>
          </thead>
          <tbody>
            {@render runSlotRow("Judge", data.runs.judge)}
            {@render runSlotRow("Daily", data.runs.daily)}
            <tr>
              <td><strong>Mirror</strong></td>
              <td>
                {#if data.runs.mirror === null}
                  <span class="muted">PDF mirror not configured or empty.</span>
                {:else}
                  {@const m = data.runs.mirror}
                  <div>
                    {`${num(m.pdfs_stored)} PDFs (${formatBytes(m.pdfs_bytes)})`}{#if m.last_target_wanted !== null}
                      {` of ${num(m.last_target_wanted)} wanted`}{#if m.last_target_wanted > 0}
                        {` (${Math.round((m.pdfs_stored / m.last_target_wanted) * 100)}%)`}
                      {/if}
                    {/if}
                  </div>
                  <div class="muted">
                    {`Text: ${num(m.texts_ok)} ok, ${num(m.texts_empty)} empty, ${num(m.texts_failed)} failed`}{#if m.last_run_at !== null}
                      {` · last mirror run ${formatUtc(m.last_run_at)}`}
                    {/if}.
                  </div>
                {/if}
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      {#if data.runs.recent.length > 0}
        <details class="abstract">
          <summary>Recent runs ({data.runs.recent.length})</summary>
          <div class="scroll-x">
            <table>
              <thead>
                <tr>
                  <th>Kind</th>
                  <th>Status</th>
                  <th class="n">Progress</th>
                  <th>Started</th>
                  <th>Finished</th>
                  <th>URL</th>
                </tr>
              </thead>
              <tbody>
                {#each data.runs.recent as r (r.id)}
                  <tr>
                    <td>{r.kind}</td>
                    <td>
                      <span class="badge {runStatusClass(r.status)}">
                        {r.status}
                      </span>
                    </td>
                    <td class="n">{formatRunProgress(r.done, r.total)}</td>
                    <td>{formatUtc(r.started_at)}</td>
                    <td>
                      {#if r.finished_at !== null}
                        {formatUtc(r.finished_at)}
                      {:else}
                        <span class="muted">
                          updated {formatUtc(r.updated_at)}
                        </span>
                      {/if}
                    </td>
                    <td>
                      {#if r.url !== null}
                        <code>{r.url}</code>
                      {:else}
                        <span class="muted">-</span>
                      {/if}
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        </details>
      {/if}
    {/if}
  </section>

  <section>
    <h2>Flags</h2>
    <form class="filters" onsubmit={handleSubmit}>
      <label>
        Project
        <select name="project" value={data.query.project ?? ""}>
          <option value="">any</option>
          {#each projectOptions as opt (opt)}
            <option value={opt}>{opt}</option>
          {/each}
        </select>
      </label>
      <label>
        Verdict
        <select name="verdict" value={data.query.verdict ?? ""}>
          <option value="">any</option>
          <option value="strong">strong</option>
          <option value="weak">weak</option>
        </select>
      </label>
      <label>
        Task
        <select name="task" value={data.query.task ?? ""}>
          <option value="">any</option>
          <option value="posted">posted</option>
          <option value="awaiting">awaiting</option>
          <option value="none">none</option>
        </select>
      </label>
      <label>
        Title contains
        <input type="search" name="q" value={data.query.q ?? ""} />
      </label>
      <button type="submit">Filter</button>
      <a href={clearHref}>Clear</a>
    </form>

    <p class="muted">
      {num(data.flags.total_matching)} flags match{#if data.flags.total_matching > 0 && data.flags.items.length === 0};
        page {data.flags.page} is past the last page, {data.flags
          .total_pages}{:else if data.flags.items.length > 0}; rows {num(
          rowStart + 1,
        )} to {num(rowStart + data.flags.items.length)}{/if}.
    </p>

    {#if data.flags.items.length > 0}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              {#each SORT_COLUMNS as col (col)}
                <th>
                  <a href={sortHref(col)}>{col}</a>{#if data.flags.sort === col}
                    {data.flags.order === "asc" ? " ▲" : " ▼"}
                  {/if}
                </th>
              {/each}
            </tr>
          </thead>
          <tbody>
            {#each data.flags.items as f (`${f.paper_id}:${f.profile}`)}
              <tr>
                <td>
                  {#if f.project !== null}
                    <a href={projectHref(f.project)} title={f.profile}>
                      {f.project}
                    </a>
                  {:else}
                    <span>{f.profile}</span>
                  {/if}
                </td>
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
                  {#if f.arxiv_url !== null}
                    <a
                      class="paper-ext"
                      href={f.arxiv_url}
                      rel="noopener noreferrer"
                    >
                      arXiv
                    </a>
                  {/if}
                </td>
                <td>
                  <a href={researchDayHref(f.day)}>{f.day}</a>
                </td>
                <td>
                  <ResearchTaskCell
                    liveTask={f.live_task}
                    taskStatus={f.task_status}
                  />
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}

    {#if data.flags.total_pages > 1}
      <nav class="pages" aria-label="Pagination">
        {#if data.flags.page > 1}
          <a
            rel="prev"
            href={pageHref(
              Math.min(data.flags.page - 1, data.flags.total_pages),
            )}
          >
            Previous
          </a>
        {/if}
        <span>Page {data.flags.page} of {data.flags.total_pages}</span>
        {#if data.flags.page < data.flags.total_pages}
          <a rel="next" href={pageHref(data.flags.page + 1)}>Next</a>
        {/if}
      </nav>
    {/if}
  </section>
</Layout>
