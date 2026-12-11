<script lang="ts">
  import Layout from "../lib/Layout.svelte";
  import { projectHref, taskHref } from "../lib/data";
  import type { ActivityData } from "../lib/types/api";

  let { data }: { data: ActivityData } = $props();
</script>

<Layout>
  <h1>Activity</h1>
  <p class="muted">
    The last {data.hours} hours, newest first. Change the window with
    <code>?hours=N</code> (at most 720).
  </p>
  {#if data.stopped_at !== null}
    <p class="muted">
      The window has more than {data.events_read_max} events and the page reads only
      that many, oldest first: it shows the {data.limit} events up to {data.stopped_at},
      not the newest ones. Use a shorter <code>?hours=N</code> to see the newest.
    </p>
  {:else if data.dropped_older}
    <p class="muted">
      The window holds more events than the page shows; only the newest {data.limit}
      are listed.
    </p>
  {/if}
  {#if data.items.length === 0}
    <p class="muted">No activity.</p>
  {:else}
    <div class="scroll-x">
      <table>
        <thead>
          <tr>
            <th>When</th><th>Who</th><th>Event</th><th>Project</th><th>
              Task
            </th><th>Detail</th>
          </tr>
        </thead>
        <tbody>
          {#each data.items as e, n (n)}
            <tr>
              <td>{e.at}</td>
              <td>{e.actor}</td>
              <td>{e.kind}</td>
              <td>
                {#if e.project !== null}
                  <a href={projectHref(e.project)}>{e.project}</a>
                {/if}
              </td>
              <td>
                {#if e.task !== null}
                  <a href={taskHref(e.task)}>{e.task}</a>
                  {#if e.task_title !== null}
                    {e.task_title}
                  {/if}
                {/if}
              </td>
              <td>
                {#if e.handoff_title !== null}
                  <div>{e.handoff_title}</div>
                  {#if e.left_to_do !== null}
                    <pre class="data">Left to do: {e.left_to_do}</pre>
                  {/if}
                {:else}
                  <code class="data">{e.data}</code>
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
</Layout>
