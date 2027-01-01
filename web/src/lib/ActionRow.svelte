<script lang="ts">
  import { SIGNIN_PATH, submitAnswer } from "./answer";
  import { taskHref } from "./data";
  import type { InboxWaiting, SignedIn } from "./types/api";

  let {
    w,
    auth = null,
    fetchImpl = fetch,
    store = localStorage,
    disabled = false,
  }: {
    w: InboxWaiting;
    /** The signed-in state; null when web sign-in is not configured. */
    auth?: SignedIn | null;
    fetchImpl?: typeof fetch;
    store?: Storage;
    /** Answering is off in this browser (docs/web-ui-redesign.md 4.3). */
    disabled?: boolean;
  } = $props();

  let note = $state("");
  let sending = $state(false);
  let done = $state<string | null>(null);
  let error = $state<string | null>(null);
  let sessionEnded = $state(false);

  async function answer(choice: string) {
    error = null;
    sessionEnded = false;
    sending = true;
    const r = await submitAnswer(w.id, choice, note, auth, store, fetchImpl);
    sending = false;
    if (r.kind === "answered") done = r.answer;
    else if (r.kind === "session-ended") sessionEnded = true;
    else error = r.message;
  }
</script>

<li class="action" id={w.anchor}>
  <strong>{w.action}</strong>
  <span class="muted">
    — <a href={taskHref(w.reference)}>{w.reference}</a>
    {w.title}, asked by {w.asked_by},
    <span title={w.asked}>{w.asked_age}</span>
  </span>
  {#if w.context_html !== null}
    <details>
      <summary>How</summary>
      <!-- The HTML is the server's sanitised markdown (markdown::render). -->
      <!-- eslint-disable-next-line svelte/no-at-html-tags -->
      <div class="md">{@html w.context_html}</div>
    </details>
  {/if}
  {#if done !== null}
    <p class="answered">Answered: {done}.</p>
  {:else}
    <fieldset disabled={sending || disabled} class="answers">
      {#each w.options as o (o.id)}
        <button type="button" onclick={() => answer(o.id)}>{o.label}</button>
      {/each}
      <label class="note">
        Note (optional)
        <input type="text" bind:value={note} />
      </label>
    </fieldset>
  {/if}
  {#if sessionEnded}
    <p class="error" role="alert">
      Your session ended.
      <a href={SIGNIN_PATH} target="_blank" rel="noopener">Sign in</a>
      in a new tab, then answer again.
    </p>
  {/if}
  {#if error !== null}<p class="error" role="alert">{error}</p>{/if}
</li>
