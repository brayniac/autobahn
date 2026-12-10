<script lang="ts">
  import type { Snippet } from "svelte";

  let { children }: { children: Snippet } = $props();
</script>

<header>
  <span class="brand">autobahn</span>
  <a href="/">Projects</a>
  <a href="/inbox">Inbox</a>
  <a href="/activity">Activity</a>
  <a href="/usage">Usage</a>
  <span class="muted">read-only</span>
</header>
<main>
  {@render children()}
</main>
