<script lang="ts">
  import { triageClass } from "./research";
  import type { ResearchLiveTask } from "./types/api";

  let {
    liveTask,
    taskStatus = "",
  }: {
    liveTask: ResearchLiveTask | null;
    taskStatus?: string;
  } = $props();
</script>

{#if liveTask !== null}
  {#if liveTask.href !== null}
    <a href={liveTask.href}>{liveTask.canonical_ref}</a>
    <span class="badge {triageClass(liveTask.status)}">{liveTask.status}</span>
    {#if liveTask.state !== null && liveTask.status !== "proposed"}
      <span class="muted">{liveTask.state}</span>
    {/if}
    {#if liveTask.inbox_href !== null}
      <a href={liveTask.inbox_href}>inbox</a>
    {/if}
    {#if liveTask.project_status !== null && liveTask.project_status !== "active"}
      <span class="tag">{liveTask.project_status}</span>
    {/if}
  {:else}
    <span>{liveTask.canonical_ref}</span>
    <span class="tag">missing</span>
  {/if}
{:else if taskStatus === "awaiting"}
  <span class="muted">awaiting</span>
{/if}
