<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import Heatmap from "../lib/Heatmap.svelte";
  import { projectHref } from "../lib/data";
  import { costSummary } from "../lib/format";
  import {
    OVERVIEW_REFRESH_MS,
    formatUpdatedUtc,
    isOverviewData,
  } from "../lib/overviewRefresh";
  import type { OverviewData } from "../lib/types/api";

  let { data }: { data: OverviewData } = $props();

  // The periods the page offers; the server clamps any ?days= to 1..=365.
  const OFFERED_DAYS = [7, 30, 90, 365];

  // A count links to the filtered board that lists exactly what it counts
  // (layout rule L4, docs/web-ui-redesign.md).
  const stateHref = (key: string, state: string) =>
    `${projectHref(key)}?state=${state}`;
  const proposedHref = (key: string) => `${projectHref(key)}?proposed=true`;

  // Current snapshot rendered on the page: follows the initial prop and
  // updates in place on each successful poll of `/overview.json`.
  let current = $derived(data);
  let lastUpdated = $state<Date>(new Date());
  let refreshState = $state<"ok" | "stale" | "expired">("ok");
  let retryRefresh: (() => void) | null = null;

  $effect(() => {
    const days = data.period.days;
    let timer: ReturnType<typeof setInterval> | null = null;
    let inFlight = false;
    let disposed = false;
    let wasHidden = document.visibilityState === "hidden";
    let controller: AbortController | null = null;

    function stopTimer() {
      if (timer !== null) {
        clearInterval(timer);
        timer = null;
      }
    }

    function startTimer() {
      if (disposed || timer !== null || document.visibilityState === "hidden") {
        return;
      }
      timer = setInterval(() => {
        void poll();
      }, OVERVIEW_REFRESH_MS);
    }

    async function poll() {
      if (disposed || inFlight) {
        return;
      }
      inFlight = true;
      const abort = new AbortController();
      controller = abort;
      try {
        const res = await fetch(`/overview.json?days=${days}`, {
          cache: "no-store",
          credentials: "same-origin",
          headers: { Accept: "application/json" },
          signal: abort.signal,
        });
        if (disposed) return;
        if (res.status === 401) {
          stopTimer();
          refreshState = "expired";
          return;
        }
        if (!res.ok) {
          refreshState = "stale";
          startTimer();
          return;
        }
        const parsed: unknown = await res.json();
        if (disposed) return;
        if (!isOverviewData(parsed)) {
          refreshState = "stale";
          startTimer();
          return;
        }
        current = parsed;
        lastUpdated = new Date();
        refreshState = "ok";
        startTimer();
      } catch {
        if (disposed) return;
        refreshState = "stale";
        startTimer();
      } finally {
        if (controller === abort) {
          controller = null;
        }
        inFlight = false;
      }
    }

    function onVisibilityChange() {
      if (document.visibilityState === "hidden") {
        wasHidden = true;
        stopTimer();
        return;
      }
      if (!wasHidden) {
        return;
      }
      wasHidden = false;
      if (refreshState !== "expired") {
        startTimer();
      }
      void poll();
    }

    retryRefresh = () => {
      void poll();
    };

    startTimer();
    document.addEventListener("visibilitychange", onVisibilityChange);

    return () => {
      disposed = true;
      retryRefresh = null;
      stopTimer();
      controller?.abort();
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  });
</script>

<svelte:head>
  <title>Projects · autobahn</title>
</svelte:head>

<Layout>
  <h1>Projects</h1>
  {#if refreshState === "stale"}
    <p class="refresh-note muted" role="status">
      Update failed — last updated {formatUpdatedUtc(lastUpdated)} (stale).
    </p>
  {:else if refreshState === "expired"}
    <p class="refresh-note muted" role="alert">
      Session expired — last updated {formatUpdatedUtc(lastUpdated)}.
      <button type="button" onclick={() => retryRefresh?.()}>Retry</button>
    </p>
  {/if}
  {#if current.projects.length === 0}
    <p class="muted">No projects.</p>
  {:else}
    <div class="scroll-x">
      <table>
        <thead>
          <tr>
            <th>Project</th><th>Status</th><th class="n">Backlog</th><th
              class="n"
            >
              Ready
            </th><th class="n">In progress</th><th class="n">Review</th><th
              class="n"
            >
              Blocked
            </th><th class="n">Proposed</th><th class="n">Research flags</th><th
              class="n"
            >
              Attention
            </th><th> Last activity </th><th class="n">
              Spend {current.period.days} d (USD)
            </th>
          </tr>
        </thead>
        <tbody>
          {#each current.projects as r (r.key)}
            <tr>
              <td>
                <a href={projectHref(r.key)} title={r.customer}>{r.key}</a>
                {r.name}
              </td>
              <td>
                <span class="badge {r.badge.class}" title={r.badge.reason}>
                  {r.badge.label}
                </span>
              </td>
              <td class="n">
                {#if r.backlog > 0}<a href={stateHref(r.key, "backlog")}>
                    {r.backlog}
                  </a>{:else}{r.backlog}{/if}
              </td>
              <td class="n">
                {#if r.ready > 0}<a href={stateHref(r.key, "ready")}>
                    {r.ready}
                  </a>{:else}{r.ready}{/if}
              </td>
              <td class="n">
                {#if r.in_progress > 0}<a
                    href={stateHref(r.key, "in_progress")}
                  >
                    {r.in_progress}
                  </a>{:else}{r.in_progress}{/if}
              </td>
              <td class="n">
                {#if r.review > 0}<a href={stateHref(r.key, "review")}>
                    {r.review}
                  </a>{:else}{r.review}{/if}
              </td>
              <td class="n">
                {#if r.blocked > 0}<a href={stateHref(r.key, "blocked")}>
                    {r.blocked}
                  </a>{:else}{r.blocked}{/if}
              </td>
              <td class="n">
                {#if r.proposed > 0}<a href={proposedHref(r.key)}>
                    {r.proposed}
                  </a>{:else}{r.proposed}{/if}
              </td>
              <td class="n">
                {#if r.research_flags > 0}<a href={proposedHref(r.key)}>
                    {r.research_flags}
                  </a>{:else}{r.research_flags}{/if}
              </td>
              <td class="n">{r.attention}</td>
              <td title={r.last_activity_at ?? undefined}>
                {r.last_activity}
              </td>
              <td class="n spend">
                {costSummary(r.spend_usd, r.spend_with_cost, r.spend_records)}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    <p class="period muted">
      Spend period:
      {#each OFFERED_DAYS as d (d)}
        {#if d === current.period.days}
          <strong>{d} days</strong>
        {:else}
          <a href="/?days={d}">{d} days</a>
        {/if}
      {/each}
      {current.period.from} to {current.period.to} (UTC). Breakdown on
      <a href="/usage?days={current.period.days}">Usage</a>.
    </p>
  {/if}

  {#if current.memory_activations.length > 0}
    <section class="activations">
      <h2>Recent memory activations</h2>
      <p class="muted">
        Owner and user-scoped memories activated in the last 14 days.
        User-scoped activations omit their description.
      </p>
      <div class="scroll-x">
        <table>
          <thead>
            <tr>
              <th>When</th><th>Scope</th><th>Approved by</th><th>Route</th><th>
                Memory
              </th><th>Description</th>
            </tr>
          </thead>
          <tbody>
            {#each current.memory_activations as a (a.memory_ids.join(",") + ":" + a.at + ":" + a.route)}
              <tr>
                <td title={a.at}>{a.age}</td>
                <td>
                  {#if a.project !== null}
                    project <a href={projectHref(a.project)}>{a.project}</a>
                  {:else}
                    {a.target}
                  {/if}
                </td>
                <td>{a.actor}</td>
                <td><code>{a.route}</code></td>
                <td>
                  {#if a.batch_id !== null}
                    batch <code>{a.batch_id}</code> ({a.count})
                  {:else}
                    <code>{a.memory_ids[0]}</code>
                  {/if}
                </td>
                <td>
                  {#if a.description !== null}
                    {a.description}
                  {:else if a.scope === "user"}
                    <span class="muted">(user-scoped; hidden)</span>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    </section>
  {/if}

  <section>
    <h2>Activity, completions and spend</h2>
    <Heatmap data={current.heatmaps} />
    <!-- Method prose stays off the page until asked for (layout rule L3,
         docs/web-ui-redesign.md). -->
    <details class="method">
      <summary>How these numbers are counted</summary>
      <p class="muted">
        Each square is one UTC day over the last 365 days. Activity: events
        recorded about the project, its tasks or its docs. Completed: events
        that moved a task to done (complete_task, release_task or update_task).
        Spend: attempts, reviews and lead windows on the day they were recorded
        (a lead window on the day of its last message).
      </p>
      <p class="muted">
        Across every project listed above. {current.heatmaps.note}
      </p>
      <p class="muted">{current.heatmaps.not_covered}</p>
    </details>
  </section>

  <p class="muted">
    Data as JSON: <a href="/overview.json?days={current.period.days}">
      /overview.json?days={current.period.days}
    </a>.
  </p>
</Layout>
