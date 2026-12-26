<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import { checkToken, clearToken, getToken, setToken } from "../lib/answer";

  let {
    fetchImpl = fetch,
    store = localStorage,
  }: { fetchImpl?: typeof fetch; store?: Storage } = $props();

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
  <p class="muted">
    The inbox answers owner questions with an answer token: a token that can
    only answer questions and read them. Issue one with
    <code>autobahn-admin token-create &lt;you&gt; --answer</code>, paste it here
    once, and this browser keeps it in its local storage. It is sent only to
    this server, as a bearer header.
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
  <p><a href="/inbox">Back to the inbox</a></p>
</Layout>
