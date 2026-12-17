<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import ResearchNav from "../lib/ResearchNav.svelte";
  import ResearchTaskCell from "../lib/ResearchTaskCell.svelte";
  import { projectHref, researchDayHref } from "../lib/data";
  import { num } from "../lib/format";
  import {
    fromPapersQuery,
    isIsoDay,
    papersHref,
    verdictClass,
  } from "../lib/research";
  import type { ResearchPapersData } from "../lib/types/api";

  let {
    data,
    navigate = (url: string) => window.location.assign(url),
  }: {
    data: ResearchPapersData;
    navigate?: (url: string) => void;
  } = $props();

  const refreshHref = $derived(papersHref(fromPapersQuery(data.query)));
  const clearHref = $derived(papersHref({ page_size: data.query.page_size }));
  const rowStart = $derived((data.page - 1) * data.page_size);

  function pageHref(targetPage: number): string {
    return papersHref({
      ...fromPapersQuery(data.query),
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
    const target = papersHref({
      title: val("title"),
      author: val("author"),
      category: val("category"),
      since: val("since"),
      until: val("until"),
      page: 1,
      page_size: data.query.page_size,
    });
    navigate(target);
  }
</script>

<svelte:head>
  <title>Papers · Research · autobahn</title>
</svelte:head>

<Layout>
  <ResearchNav current="papers" />

  <h1>Papers</h1>
  <p class="muted">
    Newest submission (v1, UTC) first. Verdicts are those of model {data.model}
    under the current prompts of {num(data.profiles.length)}
    {data.profiles.length === 1 ? "profile" : "profiles"}.
    <a href={refreshHref}>Refresh</a>
  </p>

  <form class="filters" onsubmit={handleSubmit}>
    <label>
      Title
      <input type="search" name="title" value={data.query.title ?? ""} />
    </label>
    <label>
      Author
      <input type="search" name="author" value={data.query.author ?? ""} />
    </label>
    <label>
      Category
      <input
        type="text"
        name="category"
        list="paper-categories"
        value={data.query.category ?? ""}
      />
    </label>
    <datalist id="paper-categories">
      {#each data.categories as cat (cat)}
        <option value={cat}></option>
      {/each}
    </datalist>
    <label>
      From
      <input type="date" name="since" value={data.query.since ?? ""} />
    </label>
    <label>
      To
      <input type="date" name="until" value={data.query.until ?? ""} />
    </label>
    <button type="submit">Search</button>
    <a href={clearHref}>Clear</a>
  </form>

  {#if data.items.length === 0}
    <p class="muted">
      {#if !data.category_matched}
        No stored paper is in that category.
      {:else if data.page > 1}
        No papers on this page.
      {:else}
        No papers match.
      {/if}
    </p>
  {:else}
    <p class="muted">
      Showing {num(rowStart + 1)} to {num(rowStart + data.items.length)} (page
      {num(data.page)}{data.has_more ? ", more available" : ""}).
    </p>
    <ul class="papers">
      {#each data.items as p (p.id)}
        <li class="card">
          <div class="paper-title">
            {#if p.paper_href !== null}
              <a href={p.paper_href}>{p.title}</a>
            {:else}
              {p.title}
            {/if}
            {#if p.arxiv_url !== null}
              <a class="paper-ext" href={p.arxiv_url} rel="noopener noreferrer">
                arXiv
              </a>
            {/if}
          </div>
          {#if p.authors}
            <div>{p.authors}</div>
          {/if}
          <div class="paper-meta muted">
            <span>{p.id}</span>
            {#if p.submitted_day}
              ·
              {#if isIsoDay(p.submitted_day)}
                <a href={researchDayHref(p.submitted_day)}>{p.submitted_day}</a>
              {:else}
                <span>{p.submitted_day}</span>
              {/if}
            {/if}
            {#if p.primary_category}
              · <strong>{p.primary_category}</strong>
            {/if}
            {#each p.other_categories as cat, i (`${i}:${cat}`)}
              <span class="tag">{cat}</span>
            {/each}
          </div>
          {#if p.abstract_text}
            <details class="abstract">
              <summary class="muted">Abstract</summary>
              <p>{p.abstract_text}</p>
            </details>
          {/if}
          {#if p.verdicts.length > 0 || p.none_profiles.length > 0 || p.unjudged_profiles.length > 0}
            <ul class="verdicts">
              {#each p.verdicts as v, i (`${i}:${v.profile}:${v.verdict}`)}
                <li>
                  <span class="badge {verdictClass(v.verdict)}">
                    {v.verdict}
                  </span>
                  {#if v.project !== null}
                    <a href={projectHref(v.project)} title={v.profile}>
                      {v.project}
                    </a>
                  {:else}
                    <strong>{v.profile}</strong>
                  {/if}
                  {#if v.summary}
                    <span>{v.summary}</span>
                  {/if}
                  {#if v.live_task !== null}
                    <ResearchTaskCell liveTask={v.live_task} />
                  {/if}
                </li>
              {/each}
              {#if p.none_profiles.length > 0}
                <li class="muted">none for {p.none_profiles.join(", ")}</li>
              {/if}
              {#if data.profiles.length > 0 && p.unjudged_profiles.length === data.profiles.length && p.verdicts.length === 0 && p.none_profiles.length === 0}
                <li class="muted">not judged</li>
              {:else if p.unjudged_profiles.length > 0}
                <li class="muted">
                  not judged for {p.unjudged_profiles.join(", ")}
                </li>
              {/if}
            </ul>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}

  {#if data.page > 1 || data.has_more}
    <nav class="pages" aria-label="Pagination">
      {#if data.page > 1}
        <a rel="prev" href={pageHref(data.page - 1)}>Previous</a>
      {/if}
      <span>Page {num(data.page)}</span>
      {#if data.has_more}
        <a rel="next" href={pageHref(data.page + 1)}>Next</a>
      {/if}
    </nav>
  {/if}
</Layout>
