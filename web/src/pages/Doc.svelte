<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import { projectHref } from "../lib/data";
  import type { DocData } from "../lib/types/api";

  let { data }: { data: DocData } = $props();
</script>

<svelte:head>
  <title>{data.title} · autobahn</title>
</svelte:head>

<Layout>
  <h1>{data.title}</h1>
  <p class="muted">
    <a href={projectHref(data.project)}>{data.project}</a>
    · {data.path} · version {data.version} · {data.updated_by}, {data.updated_at}
  </p>
  <!-- The HTML is the server's sanitised markdown (markdown::render). -->
  <!-- eslint-disable-next-line svelte/no-at-html-tags -->
  <div class="md">{@html data.html}</div>
</Layout>
