<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import LeadStatus from "../lib/LeadStatus.svelte";
  import QuestionCard from "../lib/QuestionCard.svelte";
  import { onMount } from "svelte";
  import { SIGNIN_PATH, clearToken, logout } from "../lib/answer";
  import { projectHref, taskHref } from "../lib/data";
  import type { InboxData } from "../lib/types/api";

  let {
    data,
    fetchImpl = fetch,
    store = localStorage,
    reload = () => location.reload(),
  }: {
    data: InboxData;
    fetchImpl?: typeof fetch;
    store?: Storage;
    reload?: () => void;
  } = $props();

  // With sign-in configured, an answer token left from before is never
  // used; delete it so no long-lived token stays in this browser.
  onMount(() => {
    if (data.auth !== null) clearToken(store);
  });

  async function signOut() {
    clearToken(store);
    await logout(fetchImpl);
    reload();
  }
</script>

<Layout>
  <h1>Inbox</h1>

  <section>
    <h2>Questions</h2>
    {#if data.auth !== null}
      {#if data.auth.actor !== null}
        <p class="muted" id="signin-state">
          Signed in as {data.auth.actor}.
          <button type="button" onclick={signOut}>Sign out</button>
        </p>
      {:else}
        <p class="muted" id="signin-state">
          <a href={SIGNIN_PATH}>Sign in</a> to answer.
        </p>
      {/if}
    {/if}
    {#if data.questions.length === 0}
      <p class="muted">No open owner questions.</p>
    {:else}
      {#if data.auth === null}
        <p class="muted">
          Owner questions from leads, newest first. Answering needs an answer
          token in this browser: set it on the <a href="/inbox/token">
            token page
          </a>.
        </p>
      {:else}
        <p class="muted">Owner questions from leads, newest first.</p>
      {/if}
      {#each data.questions as q (q.id)}
        <QuestionCard {q} auth={data.auth} {fetchImpl} {store} />
      {/each}
    {/if}
    {#if data.waiting.length > 0}
      <h3>Waiting on you</h3>
      <p class="muted">
        Answered questions whose remaining step is yours. Each line is the
        action the lead recorded.
      </p>
      <ul class="waiting">
        {#each data.waiting as w (w.reference)}
          <li>
            <a href={taskHref(w.reference)}>{w.reference}</a>
            {w.title} — {w.action}
          </li>
        {/each}
      </ul>
    {/if}
    {#if data.needs_conversion > 0}
      <p class="muted needs-conversion">
        {data.needs_conversion} needs-owner
        {data.needs_conversion === 1 ? "task carries" : "tasks carry"} no question:
        the next lead converts each into a question or removes the label. Nothing
        for you to read.
      </p>
    {/if}
  </section>

  <section class="alerts">
    <h2>Alerts</h2>
    {#if data.alerts.length === 0}
      <p class="muted">No alerts.</p>
    {:else}
      <p class="muted">
        Projects that need a lead while no client that can lead them is alive.
        Start or fix a client, change the project's lead requires, or turn its
        automatic lead off. An alert clears itself.
      </p>
      <ul class="alerts">
        {#each data.alerts as a (a.project)}
          <li>
            <a href={a.href}>{a.project}</a>
            {a.text}
            <span class="muted" title={a.raised}>({a.raised_age})</span>
          </li>
        {/each}
      </ul>
    {/if}
  </section>

  <section class="leads">
    <h2>Leads</h2>
    <p class="muted">
      Each project's lead lease and the demand for a lead. Projects that need a
      lead and have none come first, then held leases, then expired ones, then
      projects whose demand lead.enabled = false suppresses, then quiet
      projects.
    </p>
    {#each data.leads as row (row.project)}
      <LeadStatus {row} />
    {:else}
      <p class="muted">No projects.</p>
    {/each}
  </section>

  {#if data.notifications.length > 0}
    <section>
      <h2>Failed notifications</h2>
      <p class="muted">
        Push notifications that failed after their last retry in the last week.
        The questions are still open above; check the server's --notify-command
        or --notify-url.
      </p>
      <div class="scroll-x">
        <table class="notifications">
          <thead>
            <tr>
              <th>Project</th><th>Task</th><th>Kind</th><th>About</th><th
                class="n"
              >
                Attempts
              </th><th>Failed</th><th>Error</th>
            </tr>
          </thead>
          <tbody>
            {#each data.notifications as n (n.id)}
              <tr>
                <td><a href={projectHref(n.project)}>{n.project}</a></td>
                <td>
                  {#if n.task}<a href={taskHref(n.task)}>{n.task}</a>{/if}
                </td>
                <td>{n.kind}</td>
                <td>{n.about}</td>
                <td class="n">{n.attempts}</td>
                <td title={n.failed}>{n.failed_age}</td>
                <td>{n.error}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    </section>
  {/if}

  <h2>Proposed tasks</h2>
  <p class="muted">
    Proposed tasks, newest first, research flags counted below. Accept one with
    the accept_task MCP tool; decline it by setting its state to canceled with
    update_task.
  </p>
  {#if data.items.length === 0}
    <p class="muted">No proposed tasks.</p>
  {:else}
    <div class="scroll-x">
      <table>
        <thead>
          <tr>
            <th>Task</th><th>Project</th><th>Title</th><th>Created by</th><th>
              Created
            </th><th>Body</th>
          </tr>
        </thead>
        <tbody>
          {#each data.items as i (i.reference)}
            <tr>
              <td><a href={taskHref(i.reference)}>{i.reference}</a></td>
              <td><a href={projectHref(i.project)}>{i.project}</a></td>
              <td>{i.title}</td>
              <td>{i.creator}</td>
              <td>{i.created}</td>
              <td>{i.excerpt}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}

  <section>
    <h2>Research flags</h2>
    {#if data.flags.length === 0}
      <p class="muted">No open research flags.</p>
    {:else}
      <p class="muted">
        Open research flags per project. List them with search_tasks and
        proposed true, or on the project's board.
      </p>
      <div class="scroll-x">
        <table class="flags">
          <thead>
            <tr>
              <th>Project</th><th class="n">Open flags</th><th>Oldest</th>
            </tr>
          </thead>
          <tbody>
            {#each data.flags as f (f.project)}
              <tr>
                <td><a href={f.href}>{f.project}</a></td>
                <td class="n">{f.count}</td>
                <td title={f.oldest}>{f.oldest_age}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</Layout>
