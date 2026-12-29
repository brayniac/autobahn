<script lang="ts">
  import type { LeadRow } from "./types/api";

  // One project's lead status (AB-2543): on the inbox, one per project with
  // its key; on the project page, the project's own row without it.
  let { row, showProject = true }: { row: LeadRow; showProject?: boolean } =
    $props();
</script>

<div class="lead-row lead-{row.status}" data-project={row.project}>
  {#if showProject}
    <a class="lead-project" href={row.href}>{row.project}</a>
  {/if}
  {#if row.status === "quiet" && row.last_end === null}
    <span class="muted">No lead and no demand.</span>
  {:else}
    {#if row.status === "needed"}
      <strong class="lead-state">Needs a lead</strong>
    {:else if row.status === "held"}
      <strong class="lead-state">Lead held</strong>
    {:else if row.status === "expired"}
      <strong class="lead-state">Lease expired</strong>
    {:else if row.status === "off"}
      <strong class="lead-state">Off: lead.enabled = false</strong>
    {:else}
      <span class="lead-state muted">No lead</span>
    {/if}
    {#if row.lease !== null}
      <span class="lead-lease">
        {row.lease.reserved ? "reserved by" : "by"}
        {row.lease.holder}, session {row.lease
          .session}{#if row.lease.client !== null}, client {row.lease
            .client}{/if}; claimed
        <span title={row.lease.claimed}>{row.lease.claimed_age}</span>, renewed
        <span title={row.lease.renewed}>{row.lease.renewed_age}</span>, expires
        <span title={row.lease.expires}>{row.lease.expires_in}</span>
      </span>
    {:else if row.expired_lease !== null}
      <span class="lead-lease">
        expired: {row.expired_lease.holder}, session {row.expired_lease
          .session}, expired
        <span title={row.expired_lease.expires}>
          {row.expired_lease.expires_in}
        </span>, not yet swept
      </span>
    {:else if row.last_end !== null}
      <span class="lead-end">
        last session {row.last_end.session} ({row.last_end.by})
        {row.last_end.kind === "released"
          ? "released cleanly"
          : "died (lease expired)"}
        <span title={row.last_end.at}>{row.last_end.at_age}</span>
      </span>
    {/if}
    {#if row.demand_text !== ""}
      <span class="lead-demand">
        — {row.demand_text}{#if row.oldest !== null}, oldest
          <span title={row.oldest}>{row.oldest_age}</span>{/if}
      </span>
    {/if}
  {/if}
</div>
