<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import ResearchNav from "../lib/ResearchNav.svelte";
  import ResearchTaskCell from "../lib/ResearchTaskCell.svelte";
  import { projectHref, researchDayHref } from "../lib/data";
  import { num } from "../lib/format";
  import {
    digestHref,
    feedbackStateClass,
    feedbackStateLabel,
    fromDigestQuery,
    isIsoDay,
    projectFilterOptions,
    verdictClass,
  } from "../lib/research";
  import type { ResearchDigestData } from "../lib/types/api";

  let {
    data,
    navigate = (url: string) => window.location.assign(url),
  }: {
    data: ResearchDigestData;
    navigate?: (url: string) => void;
  } = $props();

  const projectOptions = $derived(
    projectFilterOptions(data.profiles, data.query.project),
  );
  const refreshHref = $derived(digestHref(fromDigestQuery(data.query)));
  const quickDates = $derived(data.available_dates.slice(0, 7));
  const selectedDateValue = $derived(
    data.mode === "pending" ? "pending" : (data.query.date ?? ""),
  );

  function handleSubmit(event: SubmitEvent) {
    event.preventDefault();
    const form = event.currentTarget as HTMLFormElement;
    const fd = new FormData(form);
    const val = (name: string) => {
      const raw = fd.get(name);
      return typeof raw === "string" && raw.trim() !== "" ? raw.trim() : null;
    };
    const dateChoice = val("date");
    const project = val("project");
    const target =
      dateChoice === "pending"
        ? digestHref({ mode: "pending", project })
        : digestHref({ date: dateChoice, project });
    navigate(target);
  }
</script>

<svelte:head>
  <title>Digest · Research · autobahn</title>
</svelte:head>

<Layout>
  <ResearchNav current="digest" />

  <h1>
    {#if data.mode === "pending"}
      Digest · Pending
    {:else if data.date !== null}
      Digest · {data.date}
    {:else}
      Digest
    {/if}
  </h1>

  <p class="muted">
    Model {data.model}. Confirmed flags appear first; rejected flags are dimmed.
    <a href={refreshHref}>Refresh</a>
  </p>

  <p class="period">
    {#if data.mode === "pending"}
      <strong>Pending</strong>
    {:else}
      <a href={digestHref({ mode: "pending", project: data.query.project })}>
        Pending
      </a>
    {/if}
    {#each quickDates as d (d)}
      {#if data.mode !== "pending" && data.date === d}
        <strong>{d}</strong>
      {:else}
        <a href={digestHref({ date: d, project: data.query.project })}>{d}</a>
      {/if}
    {/each}
  </p>

  <form class="filters" onsubmit={handleSubmit}>
    <label>
      Digest
      <select name="date" value={selectedDateValue}>
        <option value="">latest</option>
        <option value="pending">pending (undigested)</option>
        {#if data.mode !== "pending" && data.query.date !== null && !data.available_dates.includes(data.query.date)}
          <option value={data.query.date}>{data.query.date}</option>
        {/if}
        {#each data.available_dates as d (d)}
          <option value={d}>{d}</option>
        {/each}
      </select>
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
    <a href="/research/digest">Clear</a>
  </form>

  {#if data.items.length === 0}
    <p class="muted">
      {#if data.mode === "pending"}
        No pending undigested flags match.
      {:else if data.date !== null}
        No digest entries for {data.date}.
      {:else}
        No digest entries recorded yet.
      {/if}
    </p>
  {:else}
    <p class="muted">
      {num(data.items.length)}
      {data.items.length === 1 ? "flag" : "flags"}.
    </p>
    <ul class="papers">
      {#each data.items as item (`${item.paper_id}:${item.profile}`)}
        <li class="card" class:dimmed={item.feedback_state === "rejected"}>
          <div class="digest-badges">
            <span class="badge {verdictClass(item.verdict)}">
              {item.verdict}
            </span>
            <span class="badge {feedbackStateClass(item.feedback_state)}">
              {feedbackStateLabel(item.feedback_state)}
            </span>
            {#if item.project !== null}
              <a href={projectHref(item.project)} title={item.profile}>
                {item.project}
              </a>
            {:else}
              <strong>{item.profile}</strong>
            {/if}
            {#if !item.current_prompt}
              <span class="tag">older prompt</span>
            {/if}
          </div>

          <div class="paper-title">
            {#if item.paper_href !== null}
              <a href={item.paper_href}>{item.title}</a>
            {:else}
              {item.title}
            {/if}
            {#if item.arxiv_url !== null}
              <a
                class="paper-ext"
                href={item.arxiv_url}
                rel="noopener noreferrer"
              >
                arXiv
              </a>
            {/if}
          </div>

          {#if item.authors}
            <div>{item.authors}</div>
          {/if}

          <div class="paper-meta muted">
            <span>{item.paper_id}</span>
            {#if item.submitted_day}
              ·
              {#if isIsoDay(item.submitted_day)}
                <a href={researchDayHref(item.submitted_day)}>
                  {item.submitted_day}
                </a>
              {:else}
                <span>{item.submitted_day}</span>
              {/if}
            {/if}
            {#if item.primary_category}
              · <strong>{item.primary_category}</strong>
            {/if}
            {#if item.digest_date !== null}
              · digest {item.digest_date}
            {/if}
          </div>

          {#if item.matches.length > 0}
            <div class="digest-body">
              {#each item.matches as m, i (`${i}:${m}`)}
                <span class="tag">{m}</span>
              {/each}
            </div>
          {/if}

          {#if item.mechanism}
            <p class="digest-body"><strong>{item.mechanism}</strong></p>
          {/if}
          {#if item.reason}
            <p class="digest-body">{item.reason}</p>
          {/if}

          <div class="digest-foot">
            {#if item.live_task !== null}
              <ResearchTaskCell liveTask={item.live_task} />
            {/if}
            {#if item.feedback !== null}
              <span class="tag">{item.feedback.answer}</span>
              <span class="muted">{item.feedback.source}</span>
              {#if item.feedback.reason}
                <span class="muted">— {item.feedback.reason}</span>
              {/if}
            {/if}
          </div>
        </li>
      {/each}
    </ul>
  {/if}
</Layout>
