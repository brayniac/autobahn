<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import { projectHref, taskHref } from "../lib/data";
  import type { InboxData } from "../lib/types/api";

  let { data }: { data: InboxData } = $props();
</script>

<Layout>
  <h1>Inbox</h1>
  <p class="muted">
    Proposed tasks, newest first. Accept one with the accept_task MCP tool;
    decline it by setting its state to canceled with update_task.
  </p>
  {#if data.items.length === 0}
    <p class="muted">No proposed tasks.</p>
  {:else}
    <div class="scroll-x">
      <table>
        <thead>
          <tr>
            <th>Task</th><th>Project</th><th>Title</th><th>Created by</th><th>
              Created
            </th><th>Body</th>
          </tr>
        </thead>
        <tbody>
          {#each data.items as i (i.reference)}
            <tr>
              <td><a href={taskHref(i.reference)}>{i.reference}</a></td>
              <td><a href={projectHref(i.project)}>{i.project}</a></td>
              <td>{i.title}</td>
              <td>{i.creator}</td>
              <td>{i.created}</td>
              <td>{i.excerpt}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</Layout>
