<script lang="ts">
  import { onMount } from "svelte";
  import Layout from "../lib/Layout.svelte";
  import {
    SIGNIN_PATH,
    checkToken,
    clearToken,
    getToken,
    logout,
    setToken,
  } from "../lib/answer";
  import type { InboxTokenData } from "../lib/types/api";

  let {
    data = { auth: null },
    fetchImpl = fetch,
    store = localStorage,
    reload = () => location.reload(),
  }: {
    data?: InboxTokenData;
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

  // Bumped after each change to the stored token, so `has` reads it again.
  let changes = $state(0);
  let has = $derived(changes >= 0 && getToken(store) !== null);
  let input = $state("");
  let status = $state<string | null>(null);

  async function save() {
    const t = input.trim();
    if (t === "") {
      status = "Paste a token first.";
      return;
    }
    const r = await checkToken(t, fetchImpl);
    if (!r.ok) {
      status = `The server refused this token: ${r.error}`;
      return;
    }
    setToken(t, store);
    input = "";
    changes += 1;
    status = `Saved. Answers will be recorded as ${r.who}.`;
  }

  function forget() {
    clearToken(store);
    changes += 1;
    status = "Forgotten.";
  }
</script>

<Layout>
  <h1>Answer token</h1>
  {#if data.auth !== null}
    {#if data.auth.actor !== null}
      <p id="signin-state">Signed in as {data.auth.actor}.</p>
      <p class="muted">
        This server uses sign-in: the inbox answers owner questions as the
        signed-in person, and no answer token is needed in this browser.
      </p>
      <button type="button" onclick={signOut}>Sign out</button>
    {:else}
      <p id="signin-state">Not signed in.</p>
      <p class="muted">
        This server uses sign-in instead of a pasted answer token.
      </p>
      <p><a href={SIGNIN_PATH}>Sign in</a></p>
    {/if}
  {:else}
    <p class="muted">
      The inbox answers owner questions with an answer token: a token that can
      only answer questions and read them. Issue one with
      <code>autobahn-admin token-create &lt;you&gt; --answer</code>, paste it
      here once, and this browser keeps it in its local storage. It is sent only
      to this server, as a bearer header.
    </p>
    <p>
      {has ? "This browser has an answer token." : "No answer token is set."}
    </p>
    <label>
      Token
      <input type="password" autocomplete="off" bind:value={input} />
    </label>
    <button type="button" onclick={save}>Check and save</button>
    {#if has}<button type="button" onclick={forget}>Forget</button>{/if}
    {#if status !== null}<p role="status">{status}</p>{/if}
  {/if}
  <p><a href="/inbox">Back to the inbox</a></p>
</Layout>
