<script lang="ts">
  import { SIGNIN_PATH, getToken, postAnswer } from "./answer";
  import { taskHref } from "./data";
  import type { InboxQuestion, SignedIn } from "./types/api";

  let {
    q,
    auth = null,
    fetchImpl = fetch,
    store = localStorage,
  }: {
    q: InboxQuestion;
    /** The signed-in state; null when web sign-in is not configured. */
    auth?: SignedIn | null;
    fetchImpl?: typeof fetch;
    store?: Storage;
  } = $props();

  let choice = $state("");
  let note = $state("");
  let sending = $state(false);
  let done = $state<string | null>(null);
  let error = $state<string | null>(null);
  // The server answered 401 to a signed-in answer: the session expired or
  // was ended elsewhere.
  let sessionEnded = $state(false);

  async function submit() {
    error = null;
    sessionEnded = false;
    // With sign-in configured, only the session cookie answers: a stored
    // answer token is never read (the inbox deletes it). Without sign-in,
    // the stored answer token answers.
    let token: string | null = null;
    if (auth !== null) {
      if (auth.actor === null) {
        error = "Not signed in: sign in to answer.";
        return;
      }
    } else {
      token = getToken(store);
      if (token === null) {
        error = "No answer token in this browser: set one on the token page.";
        return;
      }
    }
    if (choice === "") {
      error = "Pick an option.";
      return;
    }
    if (choice === "other" && note.trim() === "") {
      error = "Say what you want in the note.";
      return;
    }
    sending = true;
    const r = await postAnswer(q.id, choice, note, token, fetchImpl);
    sending = false;
    if (r.ok) done = r.answer;
    else if (auth !== null && r.status === 401) {
      // The choice and the note stay, so the person can sign in in another
      // tab and answer again from here.
      sessionEnded = true;
    } else error = `Not answered (${r.status}): ${r.error}`;
  }
</script>

<article class="question" id={q.anchor}>
  <h3>
    <a href={taskHref(q.task)}>{q.task}</a>
    {q.title}
  </h3>
  <p class="muted">
    {q.id} · asked by {q.asked_by},
    <span title={q.asked}>{q.asked_age}</span>{#if q.client_applied}
      · applied by the asking client{/if}
  </p>
  <!-- The HTML is the server's sanitised markdown (markdown::render). -->
  <!-- eslint-disable-next-line svelte/no-at-html-tags -->
  <div class="md">{@html q.question_html}</div>
  {#if q.context_html !== null}
    <details>
      <summary>Context</summary>
      <!-- eslint-disable-next-line svelte/no-at-html-tags -->
      <div class="md">{@html q.context_html}</div>
    </details>
  {/if}
  {#if done !== null}
    <p class="answered">Answered: {done}.</p>
  {:else}
    <fieldset disabled={sending}>
      <legend>Answer</legend>
      {#each q.options as o (o.id)}
        <label class="option">
          <input
            type="radio"
            name={`answer-${q.anchor}`}
            value={o.id}
            bind:group={choice}
          />
          <strong>{o.label}</strong>
          {#if o.recommended}<span class="tag">recommended</span>{/if}
          {#if o.detail_html !== null}
            <!-- eslint-disable-next-line svelte/no-at-html-tags -->
            <div class="md detail">{@html o.detail_html}</div>
          {/if}
        </label>
      {/each}
      {#if q.allow_other}
        <label class="option">
          <input
            type="radio"
            name={`answer-${q.anchor}`}
            value="other"
            bind:group={choice}
          />
          <strong>Other</strong> (say what in the note)
        </label>
      {/if}
      <label class="note">
        Note{choice === "other" ? " (required)" : " (optional)"}
        <textarea rows="2" bind:value={note}></textarea>
      </label>
      <button type="button" onclick={submit}>Answer</button>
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
</article>
