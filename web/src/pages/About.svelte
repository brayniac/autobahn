<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import { projectHref } from "../lib/data";
  import type { AboutData } from "../lib/types/api";

  let { data }: { data: AboutData } = $props();
</script>

<svelte:head>
  <title>About {data.key} · {data.name} · autobahn</title>
</svelte:head>

<Layout>
  <h1>{data.key} · {data.name}</h1>
  <p class="muted">
    <a href={projectHref(data.key)}>back to {data.key}</a>
  </p>
  {#if data.summary_html !== null}
    <!-- The HTML is the server's sanitised markdown (markdown::render). -->
    <!-- eslint-disable-next-line svelte/no-at-html-tags -->
    <div class="md">{@html data.summary_html}</div>
  {:else}
    <p class="muted">No summary.</p>
  {/if}
</Layout>
