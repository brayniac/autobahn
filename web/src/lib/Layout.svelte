<script lang="ts">
  import type { Snippet } from "svelte";
  import { uiConfig } from "./data";

  let {
    children,
    showResearch = uiConfig().research,
  }: { children: Snippet; showResearch?: boolean } = $props();
</script>

<header>
  <span class="brand">autobahn</span>
  <a href="/">Projects</a>
  <a href="/pipeline">Pipeline</a>
  <a href="/inbox">Inbox</a>
  <a href="/leads">Leads</a>
  <a href="/activity">Activity</a>
  <a href="/usage">Usage</a>
  {#if showResearch}<a href="/research">Research</a>{/if}
  <span class="muted">read-only</span>
</header>
<main>
  {@render children()}
</main>
