<script lang="ts">
  let { current }: { current: "overview" | "day" } = $props();
</script>

<nav class="subnav" aria-label="Research">
  {#if current === "overview"}
    <strong>Overview</strong>
  {:else}
    <a href="/research">Overview</a>
  {/if}
</nav>
