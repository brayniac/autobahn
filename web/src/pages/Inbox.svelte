<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import { projectHref, taskHref } from "../lib/data";
  import type { InboxData } from "../lib/types/api";

  let { data }: { data: InboxData } = $props();
</script>

<Layout>
  <h1>Inbox</h1>
  <p class="muted">
    Proposed tasks, newest first, research flags counted below. Accept one with
    the accept_task MCP tool; decline it by setting its state to canceled with
    update_task.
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

  <section>
    <h2>Research flags</h2>
    {#if data.flags.length === 0}
      <p class="muted">No open research flags.</p>
    {:else}
      <p class="muted">
        Open research flags per project. List them with search_tasks and
        proposed true, or on the project's board.
      </p>
      <div class="scroll-x">
        <table class="flags">
          <thead>
            <tr>
              <th>Project</th><th class="n">Open flags</th><th>Oldest</th>
            </tr>
          </thead>
          <tbody>
            {#each data.flags as f (f.project)}
              <tr>
                <td><a href={f.href}>{f.project}</a></td>
                <td class="n">{f.count}</td>
                <td title={f.oldest}>{f.oldest_age}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</Layout>
