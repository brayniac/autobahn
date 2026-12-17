<script lang="ts">
  let { current }: { current: "overview" | "day" | "papers" } = $props();
</script>

<nav class="subnav" aria-label="Research">
  {#if current === "overview"}
    <strong>Overview</strong>
  {:else}
    <a href="/research">Overview</a>
  {/if}
  {#if current === "papers"}
    <strong>Papers</strong>
  {:else}
    <a href="/research/papers">Papers</a>
  {/if}
</nav>
