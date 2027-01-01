<script lang="ts">
  import ActionRow from "../lib/ActionRow.svelte";
  import Age from "../lib/Age.svelte";
  import IntakeControls from "../lib/IntakeControls.svelte";
  import Layout from "../lib/Layout.svelte";
  import QuestionCard from "../lib/QuestionCard.svelte";
  import { onMount } from "svelte";
  import { SIGNIN_PATH, clearToken, getToken, logout } from "../lib/answer";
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

  // Bumped when another tab changes the local storage and when the browser
  // restores this page from its back/forward cache, so `mode` reads the
  // token again.
  let tokenReads = $state(0);

  // The answering mode (docs/web-ui-redesign.md section 4.3): sign-in
  // configured or not, then signed in or holding a token. A signed-in
  // owner answers with the session whatever the local storage holds.
  let mode: "signed-in" | "signed-out" | "token" | "no-token" = $derived(
    data.auth !== null
      ? data.auth.actor !== null
        ? "signed-in"
        : "signed-out"
      : tokenReads >= 0 && getToken(store) !== null
        ? "token"
        : "no-token",
  );
  let answerOff = $derived(mode === "signed-out" || mode === "no-token");
  // Accept and Decline (AB-5906) only for a signed-in owner whose actor may
  // accept: not with an answer token, and not for an actor without
  // can_accept. The server refuses everyone else whatever the page shows.
  let canAccept = $derived(
    mode === "signed-in" && data.auth !== null && data.auth.can_accept,
  );

  // A proposed-task count per project, for the research flags' titles:
  // the board's `?proposed=true` lists the flags and these together.
  function proposedOf(project: string): number {
    return data.items.filter((i) => i.project === project).length;
  }

  async function signOut() {
    clearToken(store);
    await logout(fetchImpl);
    reload();
  }
</script>

<svelte:window
  onstorage={() => (tokenReads += 1)}
  onpageshow={() => (tokenReads += 1)}
/>

{#snippet stateLine()}
  {#if mode === "signed-in" && data.auth !== null}
    <p class="muted" id="signin-state">
      Signed in as {data.auth.actor} ·
      <button type="button" onclick={signOut}>Sign out</button>
    </p>
  {:else if mode === "signed-out"}
    <p class="muted" id="signin-state">
      Answering is off: not signed in. <a href={SIGNIN_PATH}>Sign in.</a>
    </p>
  {:else if mode === "no-token"}
    <p class="muted" id="signin-state">
      Answering is off: no answer token in this browser.
      <a href="/inbox/token">Set one.</a>
    </p>
  {/if}
{/snippet}

<Layout>
  <h1>Inbox</h1>

  <section>
    <h2>Questions</h2>
    {#if data.questions.length === 0}
      {#if mode === "signed-in" && data.waiting.length === 0}
        {@render stateLine()}
      {/if}
      <p class="muted">None.</p>
    {:else}
      {@render stateLine()}
      {#each data.questions as q (q.id)}
        <QuestionCard
          {q}
          auth={data.auth}
          {fetchImpl}
          {store}
          disabled={answerOff}
        />
      {/each}
    {/if}
    {#if data.waiting.length > 0}
      {#if data.questions.length === 0}{@render stateLine()}{/if}
      <h3>Waiting on you</h3>
      <p class="muted">
        Things only you can do, each one line. Tick one off with Done, or
        decline it.
      </p>
      <ul class="waiting">
        {#each data.waiting as w (w.id)}
          <ActionRow
            {w}
            auth={data.auth}
            {fetchImpl}
            {store}
            disabled={answerOff}
          />
        {/each}
      </ul>
    {/if}
    {#if data.needs_conversion > 0}
      <p class="muted needs-conversion">
        {data.needs_conversion} needs-owner
        {data.needs_conversion === 1 ? "task carries" : "tasks carry"} no open question,
        for the next lead to convert into a question or unlabel. Nothing for you to
        read.
      </p>
    {/if}
  </section>

  {#if data.alerts.length > 0 || data.notifications.length > 0}
    <section class="problems">
      <h2>Problems</h2>
      {#if data.alerts.length > 0}
        <ul class="alerts">
          {#each data.alerts as a (a.project)}
            <li>
              <a href={a.href}>{a.project}</a>
              {a.text}
              <span class="muted">
                (<Age at={a.raised} age={a.raised_age} />)
              </span>
            </li>
          {/each}
        </ul>
      {/if}
      {#if data.notifications.length > 0}
        <div class="scroll-x">
          <table class="notifications">
            <thead>
              <tr>
                <th>Project</th><th>Task</th><th>Failed</th><th>Error</th>
              </tr>
            </thead>
            <tbody>
              {#each data.notifications as n (n.id)}
                <tr
                  title="{n.kind} · {n.about} · {n.attempts} attempt{n.attempts ===
                  1
                    ? ''
                    : 's'}"
                >
                  <td><a href={projectHref(n.project)}>{n.project}</a></td>
                  <td>
                    {#if n.task}<a href={taskHref(n.task)}>{n.task}</a>{/if}
                  </td>
                  <td><Age at={n.failed} age={n.failed_age} /></td>
                  <td>{n.error}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </section>
  {/if}

  <section>
    <h2>Proposed tasks</h2>
    {#if data.items.length === 0}
      <p class="muted">None.</p>
    {:else}
      {#if !canAccept}
        <p class="muted">Accept or decline with accept_task / update_task.</p>
      {/if}
      <div class="scroll-x">
        <table class="proposed">
          <thead>
            <tr>
              <th>Task</th><th>Title</th><th>Project</th><th>By</th><th>
                Age
              </th><th></th>
              {#if canAccept}<th></th>{/if}
            </tr>
          </thead>
          <tbody>
            {#each data.items as i (i.reference)}
              <tr title={i.excerpt}>
                <td>{i.reference}</td>
                <td>{i.title}</td>
                <td><a href={projectHref(i.project)}>{i.project}</a></td>
                <td>{i.creator}</td>
                <td><Age at={i.created} age={i.created_age} /></td>
                <td><a href={taskHref(i.reference)}>view</a></td>
                {#if canAccept && i.research_flag}
                  <td class="muted">a lead answers research flags</td>
                {:else if canAccept}
                  <td>
                    <details class="intake-row">
                      <summary>Accept or decline</summary>
                      <IntakeControls
                        reference={i.reference}
                        updatedAt={i.updated_at}
                        {fetchImpl}
                      />
                    </details>
                  </td>
                {/if}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>

  <section>
    <h2>Research flags</h2>
    {#if data.flags.length === 0}
      <p class="muted">None.</p>
    {:else}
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
                <td><a href={projectHref(f.project)}>{f.project}</a></td>
                <td class="n">
                  <a
                    href={f.href}
                    title="{f.count} of the {f.count +
                      proposedOf(f.project)} listed there"
                  >
                    {f.count}
                  </a>
                </td>
                <td><Age at={f.oldest} age={f.oldest_age} /></td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</Layout>
