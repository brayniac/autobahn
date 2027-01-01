<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import Age from "../lib/Age.svelte";
  import { projectHref, taskHref } from "../lib/data";
  import type { ActivityData, ActivityItem } from "../lib/types/api";

  let {
    data,
    navigate = (url: string) => window.location.assign(url),
  }: {
    data: ActivityData;
    navigate?: (url: string) => void;
  } = $props();

  // The CSP's `form-action 'none'` blocks a plain GET submit, so the form
  // navigates itself, as the usage and research pages' filter forms do.
  function handleSubmit(event: SubmitEvent) {
    event.preventDefault();
    const fd = new FormData(event.currentTarget as HTMLFormElement);
    const raw = fd.get("project");
    const project = typeof raw === "string" ? raw.trim() : "";
    navigate(
      project === ""
        ? `/activity?hours=${data.hours}`
        : `/activity?project=${encodeURIComponent(project)}&hours=${data.hours}`,
    );
  }

  // The items come newest first with their day heading; adjacent items of
  // one day form a group (§4.6 item 3 of docs/web-ui-redesign.md).
  const days = $derived.by(() => {
    const out: { day: string; items: ActivityItem[] }[] = [];
    for (const e of data.items) {
      const last = out[out.length - 1];
      if (last !== undefined && last.day === e.day) {
        last.items.push(e);
      } else {
        out.push({ day: e.day, items: [e] });
      }
    }
    return out;
  });
</script>

<svelte:head>
  <title>Activity · autobahn</title>
</svelte:head>

<Layout>
  <h1>Activity</h1>

  <form class="filters" onsubmit={handleSubmit}>
    <label>
      Project
      <select name="project">
        <option value="" selected={data.project_filter === null}>All</option>
        {#each data.project_keys as k (k)}
          <option value={k} selected={data.project_filter === k}>{k}</option>
        {/each}
      </select>
    </label>
    <button type="submit">Show</button>
    {#if data.project_filter !== null}
      <a class="clear" href={data.project_clear_href}>
        project: {data.project_filter} ✕
      </a>
    {/if}
  </form>
  {#if data.project_note !== null}
    <p class="muted project-note">
      {data.project_note}; <a href={data.project_clear_href}>every project</a>.
    </p>
  {/if}

  <p class="period">
    Window:
    {#each data.window_links as w (w.hours)}
      {#if w.current}
        <strong>{w.label}</strong>
      {:else}
        <a href={w.href}>{w.label}</a>
      {/if}
    {/each}
  </p>

  {#if data.stopped_at !== null}
    <p class="muted">
      The window has more than {data.events_read_max} events and the page reads only
      that many, oldest first: it shows the {data.limit} events up to {data.stopped_at},
      not the newest ones. Choose a shorter window to see the newest.
    </p>
  {:else if data.dropped_older}
    <p class="muted">
      The window holds more events than the page shows; only the newest {data.limit}
      are listed.
    </p>
  {/if}

  {#if data.items.length === 0}
    <p class="muted">None.</p>
  {:else}
    {#each days as g, gi (gi)}
      <section class="day">
        <h2>{g.day}</h2>
        <div class="scroll-x">
          <table>
            <thead>
              <tr>
                <th>When</th><th>Who</th><th>Project</th><th>Task</th><th>
                  Detail
                </th>
              </tr>
            </thead>
            <tbody>
              {#each g.items as e, n (n)}
                <tr>
                  <td><Age at={e.at} age={e.at_age} /></td>
                  <td>{e.actor}</td>
                  <td>
                    {#if e.project !== null}
                      <a href={projectHref(e.project)}>{e.project}</a>
                    {/if}
                  </td>
                  <td>
                    {#if e.task !== null}
                      <a href={taskHref(e.task)}>{e.task}</a>
                      {#if e.task_title !== null}
                        {e.task_title}
                      {/if}
                    {/if}
                  </td>
                  <td>
                    <span class="summary" title={e.kind}>{e.summary}</span>
                    {#if e.handoff_title !== null}
                      <div>{e.handoff_title}</div>
                      {#if e.left_to_do !== null}
                        <pre class="data">Left to do: {e.left_to_do}</pre>
                      {/if}
                    {/if}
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
      </section>
    {/each}
  {/if}

  <section class="activations">
    <h2>Recent memory activations</h2>
    {#if data.memory_activations.length === 0}
      <p class="muted">None.</p>
    {:else}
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
            {#each data.memory_activations as a (a.memory_ids.join(",") + ":" + a.at + ":" + a.route)}
              <tr>
                <td><Age at={a.at} age={a.age} /></td>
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
    {/if}
  </section>
</Layout>
