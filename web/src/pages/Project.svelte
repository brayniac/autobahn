<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import LeadStatus from "../lib/LeadStatus.svelte";
  import Age from "../lib/Age.svelte";
  import {
    boardWsHref,
    docHref,
    projectHref,
    taskHref,
    wsHref,
  } from "../lib/data";
  import { coverage, plural, usd } from "../lib/format";
  import type { ProjectData, UsageLine } from "../lib/types/api";

  let { data }: { data: ProjectData } = $props();

  const usageLine = (u: UsageLine) =>
    [
      `Spend ${u.days} d: ${u.total.cost_usd === null ? "no recorded cost" : "$" + usd(u.total.cost_usd)}`,
      plural(u.attempts, "attempt"),
      plural(u.reviews, "review"),
      plural(u.lead_windows, "lead window"),
    ].join(" · ");
</script>

<svelte:head>
  <title>{data.key} · {data.name} · autobahn</title>
</svelte:head>

<Layout>
  <h1>
    {data.key} · {data.name}
    {#if data.has_summary}
      <a class="about" href="{projectHref(data.key)}/about">About</a>
    {/if}
  </h1>
  <p class="muted">
    {[data.customer, data.status, data.repo]
      .filter((x) => x !== null)
      .join(" · ")}
  </p>

  <section class="lead">
    <h2>Lead</h2>
    <LeadStatus row={data.lead} />
    <p class="muted lead-settings">
      Automatic lead {data.lead_enabled ? "on" : "off"} · requires {data
        .lead_requires.length > 0
        ? data.lead_requires.join(", ")
        : "no tags"} · unattended merge {data.lead_allow_merge
        ? "allowed"
        : "not allowed"}
    </p>
    <h3>Clients</h3>
    {#if data.clients.length === 0}
      <p class="muted">No registered client lists this project.</p>
    {:else}
      <div class="scroll-x">
        <table class="clients">
          <thead>
            <tr>
              <th>Client</th><th>Tags</th><th>Facts</th><th>Last seen</th><th>
                State
              </th>
            </tr>
          </thead>
          <tbody>
            {#each data.clients as c (c.id)}
              <tr>
                <td title="{c.id} · {c.owner} · {c.version}">{c.display}</td>
                <td>{c.tags.join(", ")}</td>
                <td>{c.facts.join(", ")}</td>
                <td title={c.last_seen}>{c.last_seen_age}</td>
                <td>
                  {c.alive ? "alive" : "stale"}{#if !c.capable}
                    · missing {c.missing.join(", ")}{/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>

  <section class="project-view">
    <h2>{data.view === "board" ? "Board" : "Pipeline"}</h2>
    <p class="view-switch">
      View:
      {#if data.view === "pipeline"}
        <strong>Pipeline</strong>
      {:else}
        <a href={data.pipeline_href}>Pipeline</a>
      {/if}
      ·
      {#if data.view === "board"}
        <strong>Board</strong>
      {:else}
        <a href={data.board_href}>Board</a>
      {/if}
    </p>
    {#if data.view_note !== null}
      <p class="muted">{data.view_note}</p>
    {/if}
    {#if data.ws_filter !== null}
      <p>
        <a href={data.ws_clear_href}>Workstream: {data.ws_filter} ✕</a>
      </p>
    {/if}
    {#if data.ws_note !== null}
      <p class="muted">{data.ws_note}</p>
    {/if}
    {#if data.pipeline !== null}
      {@const pl = data.pipeline}
      {#if pl.stage_filter !== null}
        <p>
          <a href={pl.stage_clear_href}>Stage: {pl.stage_filter} ✕</a>
        </p>
      {/if}
      {#if pl.stage_note !== null}
        <p class="muted">{pl.stage_note}</p>
      {/if}
      {#if pl.waiting.length > 0}
        <div class="waiting-band">
          <h3>Waiting</h3>
          {#each pl.waiting as c (c.stage)}
            <div class="stage-group stage-{c.stage}">
              <h4><a href={c.href}>{c.title} ({c.count})</a></h4>
              {#if c.rows.length === 0}
                <p class="muted">None.</p>
              {:else}
                <ul class="stage-rows">
                  {#each c.rows as t (t.reference)}
                    <li>
                      {#if t.stage !== c.stage}
                        <span class="tag stage">{t.stage}</span>
                      {/if}
                      <a class="ref" href={taskHref(t.reference)}>
                        {t.reference}
                      </a>
                      {t.title}
                      {#if t.detail !== ""}
                        <span class="muted">· {t.detail}</span>
                      {/if}
                      {#if t.ws !== null}
                        <span class="tag ws{t.ws.color}">{t.ws.name}</span>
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
              {/if}
              {#if c.more !== null}
                <a href={c.more.href}>+{c.more.count} more</a>
              {/if}
            </div>
          {/each}
          {#if pl.needs_conversion > 0}
            <p class="muted needs-conversion">
              {pl.needs_conversion} needs-owner {pl.needs_conversion === 1
                ? "task"
                : "tasks"} without a question: needs conversion by the lead
            </p>
          {/if}
        </div>
      {/if}
      {#if pl.strip.length > 0}
        <div class="board strip">
          {#each pl.strip as c (c.stage)}
            <div class="col stage-{c.stage}">
              <h3><a href={c.href}>{c.title} ({c.count})</a></h3>
              <ul class="stage-rows">
                {#each c.rows as t (t.reference)}
                  <li>
                    <a class="ref" href={taskHref(t.reference)}>
                      {t.reference}
                    </a>
                    {t.title}
                    {#if t.ws !== null}
                      <span class="tag ws{t.ws.color}">{t.ws.name}</span>
                    {/if}
                    {#if t.detail !== ""}
                      <div class="muted">{t.detail}</div>
                    {/if}
                  </li>
                {/each}
              </ul>
              {#if c.more !== null}
                <a href={c.more.href}>+{c.more.count} more</a>
              {/if}
            </div>
          {/each}
        </div>
      {/if}
      {#if pl.done !== null}
        <p class="muted done-count">
          Done in the last {pl.done_days} days: {pl.done}
        </p>
        <p class="muted period">
          Period:
          {#each data.period_links as p (p.days)}
            {#if p.current}
              <strong>{p.days} days</strong>
            {:else}
              <a href={p.href}>{p.days} days</a>
            {/if}
          {/each}
        </p>
      {/if}
    {/if}
    {#if data.view === "board"}
      {#if data.state_filter !== null}
        <p>
          <a href={data.state_clear_href}>State: {data.state_filter} ✕</a>
        </p>
      {/if}
      {#if data.proposed_filter !== null}
        <p>
          <a href={data.proposed_clear_href}>{data.proposed_filter} ✕</a>
        </p>
      {/if}
      {#if data.state_note !== null}
        <p class="muted">{data.state_note}</p>
      {/if}
      {#if data.proposed_note !== null}
        <p class="muted">{data.proposed_note}</p>
      {/if}
      <div class="board">
        {#each data.columns as c (c.title)}
          <div class="col">
            <h3>{c.title} ({c.count})</h3>
            {#each c.cards as t (t.reference)}
              <div class="card">
                <a class="ref" href={taskHref(t.reference)}>{t.reference}</a>
                <span class="tag p{t.priority}">P{t.priority}</span>
                {#if t.proposed}<span class="tag proposed">proposed</span>{/if}
                {#if t.ws !== null}
                  <a
                    class="tag ws{t.ws.color}"
                    href={boardWsHref(data.key, t.ws.slug)}
                  >
                    {t.ws.name}
                  </a>
                {/if}
                <div>{t.title}</div>
                {#each t.labels as l (l)}<span class="tag">{l}</span>{/each}
                {#if t.who !== null}<div class="muted">{t.who}</div>{/if}
                {#if t.held_creator !== null}
                  <div>
                    <span class="tag held">held</span> created by {t.held_creator}
                  </div>
                {/if}
              </div>
            {/each}
            {#if c.more !== null}
              <a href={c.more.href}>+{c.more.count} more</a>
            {/if}
          </div>
        {/each}
      </div>
    {/if}
  </section>

  <section>
    <h2>Workstreams</h2>
    {#if data.workstreams.length === 0}
      <p class="muted">None.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Workstream</th><th>State</th><th>Goal</th><th class="n">
                Open
              </th><th class="n">Done</th>
            </tr>
          </thead>
          <tbody>
            {#each data.workstreams as w (w.slug)}
              <tr>
                <td>
                  <a
                    class="tag ws{w.color}"
                    href={data.view === "board"
                      ? boardWsHref(data.key, w.slug)
                      : wsHref(data.key, w.slug)}
                    title={w.goal}
                  >
                    {w.name}
                  </a>
                  <span class="muted">{w.slug}</span>
                </td>
                <td>{w.state}</td>
                <td>{w.goal}</td>
                <td class="n">{w.open_tasks}</td>
                <td class="n">{w.done_tasks}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>

  <!-- The usage line covers the whole project and ignores ?ws=; the
       figures behind it are on /usage?project=KEY (layout rule L1,
       docs/web-ui-redesign.md). -->
  <section class="usage">
    <h2>Usage</h2>
    <p>
      <a href={data.usage.href} title={coverage(data.usage.total)}>
        {usageLine(data.usage)}
      </a>
    </p>
  </section>

  <section>
    <h2>Recent activity</h2>
    {#if data.events.length === 0}
      <p class="muted">None.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>When</th><th>Who</th><th>About</th><th>Detail</th>
            </tr>
          </thead>
          <tbody>
            {#each data.events as e, n (n)}
              <tr>
                <td><Age at={e.at} age={e.at_age} /></td>
                <td>{e.actor}</td>
                <td>
                  {#if e.task !== null}
                    <a href={taskHref(e.task)}>{e.task}</a>
                  {:else if e.doc !== null}
                    <a href={docHref(e.doc.project, e.doc.path)}>
                      {e.doc.path}
                    </a>
                  {/if}
                </td>
                <td>
                  <span class="summary" title={e.kind}>{e.summary}</span>
                  {#if e.data !== ""}
                    <details class="event-data">
                      <summary>{e.kind}</summary>
                      <code class="data">{e.data}</code>
                    </details>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
    <p><a href={data.activity_href}>All activity for {data.key}</a></p>
  </section>

  <section>
    <h2>Docs</h2>
    {#if data.docs.length === 0}
      <p class="muted">None.</p>
    {:else}
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>Path</th><th>Title</th><th class="n">Version</th><th>
                Updated by
              </th>
            </tr>
          </thead>
          <tbody>
            {#each data.docs as d (d.path)}
              <tr>
                <td><a href={docHref(data.key, d.path)}>{d.path}</a></td>
                <td>{d.title}</td>
                <td class="n">{d.version}</td>
                <td>{d.updated_by}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</Layout>
