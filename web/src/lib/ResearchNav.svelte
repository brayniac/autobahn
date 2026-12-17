<script lang="ts">
  let {
    current,
  }: {
    current: "overview" | "day" | "papers" | "paper" | "digest" | "feedback";
  } = $props();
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
  {#if current === "digest"}
    <strong>Digest</strong>
  {:else}
    <a href="/research/digest">Digest</a>
  {/if}
  {#if current === "feedback"}
    <strong>Feedback</strong>
  {:else}
    <a href="/research/feedback">Feedback</a>
  {/if}
</nav>
