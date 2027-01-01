<script lang="ts">
  // Accept or Decline one proposed task (AB-5906), for a signed-in owner
  // whose actor may accept. The page renders this only for such an owner;
  // the server checks again on every request.
  import { SIGNIN_PATH } from "./answer";
  import {
    intakeClosed,
    postAccept,
    postDecline,
    type IntakeTask,
  } from "./intake";

  let {
    reference,
    updatedAt,
    fetchImpl = fetch,
  }: {
    reference: string;
    /** The task's updated_at as the page read it (RFC 3339). */
    updatedAt: string;
    fetchImpl?: typeof fetch;
  } = $props();

  let target = $state<"backlog" | "ready">("backlog");
  let priority = $state("");
  let reason = $state("");
  let sending = $state(false);
  let error = $state<string | null>(null);
  let sessionEnded = $state(false);
  // What the last answer came to: the task as the server returned it.
  let done = $state<{ verb: string; task: IntakeTask } | null>(null);
  // After a refusal because the task changed: the task as it is now, and
  // the updated_at the next try sends.
  let changed = $state<{ message: string; task: IntakeTask | null } | null>(
    null,
  );
  let reread = $state<string | null>(null);
  let readAt = $derived(reread ?? updatedAt);
  // Another tab, or someone else, may have accepted or declined it since.
  let closed = $derived(changed?.task != null && intakeClosed(changed.task));

  async function send(action: "accept" | "decline") {
    error = null;
    sessionEnded = false;
    if (action === "decline" && reason.trim() === "") {
      error = "Say in one line why you decline it.";
      return;
    }
    sending = true;
    const r =
      action === "accept"
        ? await postAccept(
            reference,
            {
              updated_at: readAt,
              state: target,
              priority: priority === "" ? null : Number(priority),
            },
            fetchImpl,
          )
        : await postDecline(reference, readAt, reason, fetchImpl);
    sending = false;
    if (r.kind === "done") {
      changed = null;
      done = {
        verb: action === "accept" ? "Accepted" : "Declined",
        task: r.task,
      };
    } else if (r.kind === "changed") {
      changed = { message: r.message, task: r.task };
      if (r.task !== null) reread = r.task.updated_at;
    } else if (r.kind === "session-ended") sessionEnded = true;
    else error = r.message;
  }
</script>

<div class="intake">
  {#if done !== null}
    <p class="answered">
      {done.verb}: {done.task.reference} is now {done.task.state}, P{done.task
        .priority}.
    </p>
  {:else}
    {#if changed !== null}
      <div class="changed" role="alert">
        <p class="error">{changed.message}</p>
        {#if changed.task !== null}
          <p>
            Now: <strong>{changed.task.title}</strong>
            <span class="muted">
              · {changed.task.state}{changed.task.proposed ? ", proposed" : ""}
              · updated
              <time datetime={changed.task.updated_at}>
                {changed.task.updated_at}
              </time>
            </span>
          </p>
          {#if changed.task.excerpt !== ""}
            <p class="muted excerpt">{changed.task.excerpt}</p>
          {/if}
          {#if !closed}
            <p class="muted">
              Read it, then accept or decline what it says now.
            </p>
          {/if}
        {/if}
      </div>
    {/if}
    {#if !closed}
      <fieldset disabled={sending} class="intake-accept">
        <label>
          To
          <select bind:value={target}>
            <option value="backlog">backlog</option>
            <option value="ready">ready</option>
          </select>
        </label>
        <label>
          Priority
          <select bind:value={priority}>
            <option value="">unchanged</option>
            <option value="0">P0</option>
            <option value="1">P1</option>
            <option value="2">P2</option>
            <option value="3">P3</option>
          </select>
        </label>
        <button type="button" onclick={() => send("accept")}>Accept</button>
      </fieldset>
      <fieldset disabled={sending} class="intake-decline">
        <label>
          Reason
          <input type="text" maxlength="500" bind:value={reason} />
        </label>
        <button type="button" onclick={() => send("decline")}>Decline</button>
      </fieldset>
    {/if}
  {/if}
  {#if sessionEnded}
    <p class="error" role="alert">
      Your session ended.
      <a href={SIGNIN_PATH} target="_blank" rel="noopener">Sign in</a>
      in a new tab, then try again.
    </p>
  {/if}
  {#if error !== null}<p class="error" role="alert">{error}</p>{/if}
</div>
