<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import ResearchNav from "../lib/ResearchNav.svelte";
  import ResearchTaskCell from "../lib/ResearchTaskCell.svelte";
  import { projectHref } from "../lib/data";
  import { num } from "../lib/format";
  import {
    feedbackHref,
    formatPrecision,
    fromFeedbackQuery,
    projectFilterOptions,
    verdictClass,
  } from "../lib/research";
  import type { ResearchFeedbackData } from "../lib/types/api";

  let {
    data,
    navigate = (url: string) => window.location.assign(url),
  }: {
    data: ResearchFeedbackData;
    navigate?: (url: string) => void;
  } = $props();

  const projectOptions = $derived(
    projectFilterOptions(
      data.by_profile.map((r) => ({ name: r.profile, project: r.project })),
      data.query.project,
    ),
  );
  const refreshHref = $derived(feedbackHref(fromFeedbackQuery(data.query)));
  const clearHref = $derived(
    feedbackHref({ reasons_limit: data.query.reasons_limit }),
  );
  const nonEmptyReasons = $derived(
    data.not_relevant_reasons.filter((g) => g.total > 0 || g.items.length > 0),
  );

  function handleSubmit(event: SubmitEvent) {
    event.preventDefault();
    const form = event.currentTarget as HTMLFormElement;
    const fd = new FormData(form);
    const val = (name: string) => {
      const raw = fd.get(name);
      return typeof raw === "string" && raw.trim() !== "" ? raw.trim() : null;
    };
    const target = feedbackHref({
      since: val("since"),
      until: val("until"),
      project: val("project"),
      reasons_limit: data.query.reasons_limit,
    });
    navigate(target);
  }
</script>

<svelte:head>
  <title>Feedback · Research · autobahn</title>
</svelte:head>

<Layout>
  <ResearchNav current="feedback" />

  <h1>Feedback</h1>
  <p class="muted">
    {#if data.model !== null}
      Model {data.model}.
    {/if}
    Flag triage happens in each project's proposed-task inbox; open inbox counts below
    are read live from autobahn.
    <a href={refreshHref}>Refresh</a>
  </p>

  <form class="filters" onsubmit={handleSubmit}>
    <label>
      From
      <input type="date" name="since" value={data.query.since ?? ""} />
    </label>
    <label>
      To
      <input type="date" name="until" value={data.query.until ?? ""} />
    </label>
    <label>
      Project
      <select name="project" value={data.query.project ?? ""}>
        <option value="">any</option>
        {#each projectOptions as opt (opt)}
          <option value={opt}>{opt}</option>
        {/each}
      </select>
    </label>
    <button type="submit">Filter</button>
    <a href={clearHref}>Clear</a>
  </form>

  <section>
    <h2>Precision &amp; volume by profile</h2>
    {#if data.by_profile.length === 0}
      <p class="muted">No profiles match.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Profile</th><th class="n">Open inbox</th><th class="n">
                Posted
              </th><th class="n">Relevant</th><th class="n">Not relevant</th><th
                class="n"
              >
                None
              </th><th class="n">Awaiting</th><th class="n">Strong prec.</th><th
                class="n"
              >
                Weak prec.
              </th><th class="n">Overall prec.</th><th class="n">
                Recall samples
              </th>
            </tr>
          </thead>
          <tbody>
            {#each data.by_profile as row (row.profile)}
              <tr>
                <td>
                  {#if row.project !== null}
                    <a href={projectHref(row.project)} title={row.profile}>
                      {row.project}
                    </a>
                    <div class="muted">
                      <a
                        href={feedbackHref({
                          since: data.query.since,
                          until: data.query.until,
                          project: row.profile,
                          reasons_limit: data.query.reasons_limit,
                        })}
                      >
                        {row.profile}
                      </a>
                    </div>
                  {:else}
                    <a
                      href={feedbackHref({
                        since: data.query.since,
                        until: data.query.until,
                        project: row.profile,
                        reasons_limit: data.query.reasons_limit,
                      })}
                    >
                      {row.profile}
                    </a>
                  {/if}
                </td>
                <td class="n">
                  {#if row.inbox_href !== null}
                    <a href={row.inbox_href}>{num(row.open_flags)}</a>
                  {:else}
                    <span class="muted">-</span>
                  {/if}
                </td>
                <td class="n">{num(row.posted_flags)}</td>
                <td class="n">{num(row.answered_relevant)}</td>
                <td class="n">{num(row.answered_not_relevant)}</td>
                <td class="n">{num(row.answered_none)}</td>
                <td class="n">{num(row.awaiting_feedback)}</td>
                <td class="n">
                  {formatPrecision(
                    row.strong_precision,
                    row.strong_relevant,
                    row.strong_not_relevant,
                  )}
                </td>
                <td class="n">
                  {formatPrecision(
                    row.weak_precision,
                    row.weak_relevant,
                    row.weak_not_relevant,
                  )}
                </td>
                <td class="n">
                  {formatPrecision(
                    row.overall_precision,
                    row.answered_relevant,
                    row.answered_not_relevant,
                  )}
                </td>
                <td class="n">
                  {#if row.recall_samples_posted > 0}
                    {num(row.recall_samples_relevant)}/{num(
                      row.recall_samples_relevant +
                        row.recall_samples_not_relevant,
                    )} ({num(row.recall_samples_posted)} posted)
                  {:else}
                    <span class="muted">0</span>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
          <tfoot>
            <tr>
              <th>Total</th>
              <th class="n">{num(data.total_open_flags)}</th>
              <th class="n">{num(data.totals.posted_flags)}</th>
              <th class="n">{num(data.totals.answered_relevant)}</th>
              <th class="n">{num(data.totals.answered_not_relevant)}</th>
              <th class="n">{num(data.totals.answered_none)}</th>
              <th class="n">{num(data.totals.awaiting_feedback)}</th>
              <th class="n">
                {formatPrecision(
                  data.totals.strong_precision,
                  data.totals.strong_relevant,
                  data.totals.strong_not_relevant,
                )}
              </th>
              <th class="n">
                {formatPrecision(
                  data.totals.weak_precision,
                  data.totals.weak_relevant,
                  data.totals.weak_not_relevant,
                )}
              </th>
              <th class="n">
                {formatPrecision(
                  data.totals.overall_precision,
                  data.totals.answered_relevant,
                  data.totals.answered_not_relevant,
                )}
              </th>
              <th class="n">
                {#if data.totals.recall_samples_posted > 0}
                  {num(data.totals.recall_samples_relevant)}/{num(
                    data.totals.recall_samples_relevant +
                      data.totals.recall_samples_not_relevant,
                  )} ({num(data.totals.recall_samples_posted)} posted)
                {:else}
                  <span class="muted">0</span>
                {/if}
              </th>
            </tr>
          </tfoot>
        </table>
      </div>
    {/if}
  </section>

  <section>
    <h2>Not-relevant reasons</h2>
    {#if nonEmptyReasons.length === 0}
      <p class="muted">No not-relevant feedback recorded in this window.</p>
    {:else}
      {#each nonEmptyReasons as group (group.profile)}
        <h3>
          {#if group.project !== null}
            <a href={projectHref(group.project)}>{group.project}</a>
            <span class="muted">({group.profile})</span>
          {:else}
            {group.profile}
          {/if}
          <span class="muted">
            · {#if group.items.length < group.total}
              showing {num(group.items.length)} of {num(group.total)}
            {:else}
              {num(group.total)}
            {/if}
          </span>
        </h3>
        <div class="scroll-x">
          <table>
            <thead>
              <tr>
                <th>Verdict</th><th>Paper</th><th>Reason</th><th>Source</th><th>
                  Task
                </th><th>Answered</th>
              </tr>
            </thead>
            <tbody>
              {#each group.items as item, i (`${i}:${item.paper_id}:${item.answered_at}`)}
                <tr>
                  <td>
                    <span class="badge {verdictClass(item.verdict)}">
                      {item.verdict}
                    </span>
                  </td>
                  <td>
                    {#if item.paper_href !== null}
                      <a href={item.paper_href}>{item.title}</a>
                    {:else}
                      {item.title}
                    {/if}
                    <div class="muted">
                      {item.paper_id}{#if item.arxiv_url !== null}
                        ·
                        <a href={item.arxiv_url} rel="noopener noreferrer">
                          arXiv
                        </a>
                      {/if}
                    </div>
                  </td>
                  <td>{item.reason ?? ""}</td>
                  <td>{item.source}</td>
                  <td>
                    <ResearchTaskCell liveTask={item.live_task} />
                  </td>
                  <td class="muted">{item.answered_at}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/each}
    {/if}
  </section>
</Layout>
