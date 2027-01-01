<script lang="ts">
  // `/leads` (docs/web-ui-redesign.md section 4.4): are the leads healthy,
  // and who holds what. The ordering is the grouping: one table per lead
  // state, in the order the server sorts the rows.
  import Age from "../lib/Age.svelte";
  import Layout from "../lib/Layout.svelte";
  import type { LeadRow, LeadsData } from "../lib/types/api";

  let { data }: { data: LeadsData } = $props();

  const GROUPS: { status: string; label: string; badge: string }[] = [
    { status: "needed", label: "Needs a lead", badge: "needs-you" },
    { status: "held", label: "Held", badge: "with-lead" },
    { status: "expired", label: "Expired", badge: "waiting" },
    { status: "off", label: "Off", badge: "quiet" },
    { status: "quiet", label: "Quiet", badge: "quiet" },
  ];

  let groups = $derived(
    GROUPS.map((g) => ({
      ...g,
      rows: data.leads.filter((r) => r.status === g.status),
    })).filter((g) => g.rows.length > 0),
  );

  function badgeTitle(r: LeadRow): string | undefined {
    return r.status === "off"
      ? "lead.enabled = false: no client launches a lead for this demand"
      : undefined;
  }

  function lease(r: LeadRow) {
    return r.lease ?? r.expired_lease;
  }

  function holderTitle(r: LeadRow): string | undefined {
    const l = lease(r);
    if (l === null) return undefined;
    const parts = [`session ${l.session}`];
    if (l.client !== null) parts.push(`client ${l.client}`);
    if (l.reserved) parts.push("launch reservation");
    return parts.join(" · ");
  }

  const stateTitle = $derived(
    `alive: seen within ${data.alive_minutes} min; stale: not seen since; ` +
      `deleted after ${data.retention_days} days unseen`,
  );
</script>

<Layout>
  <h1>Leads</h1>

  {#each groups as g (g.status)}
    <section class="lead-group" data-status={g.status}>
      <h2>{g.label}</h2>
      <div class="scroll-x">
        <table class="leads">
          <thead>
            <tr>
              <th>Project</th><th>State</th><th>Holder</th><th>Expires</th><th>
                Demand
              </th><th>Oldest</th>
            </tr>
          </thead>
          <tbody>
            {#each g.rows as r (r.project)}
              {@const l = lease(r)}
              <tr class="lead-{r.status}" data-project={r.project}>
                <td><a href={r.href}>{r.project}</a></td>
                <td>
                  <span class="badge {g.badge}" title={badgeTitle(r)}>
                    {g.label}
                  </span>
                </td>
                <td title={holderTitle(r)}>
                  {#if l !== null}
                    {l.holder}
                  {:else if r.last_end !== null}
                    <span class="muted">
                      last {r.last_end.by}
                      {r.last_end.kind === "released"
                        ? "released"
                        : "died (lease expired)"}
                      <Age at={r.last_end.at} age={r.last_end.at_age} />
                    </span>
                  {/if}
                </td>
                <td>
                  {#if r.lease !== null}
                    <Age at={r.lease.expires} age={r.lease.expires_in} />
                  {:else if r.expired_lease !== null}
                    expired <Age
                      at={r.expired_lease.expires}
                      age={r.expired_lease.expires_in}
                    />
                  {/if}
                </td>
                <td>{r.demand_text}</td>
                <td>
                  {#if r.oldest !== null && r.oldest_age !== null}
                    <Age at={r.oldest} age={r.oldest_age} />
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    </section>
  {:else}
    <p class="muted">None.</p>
  {/each}

  <section class="clients">
    <h2>Clients</h2>
    <p><a href="/accounts">Accounts</a>: budgets and quota per client</p>
    {#if data.clients.length === 0}
      <p class="muted">None.</p>
    {:else}
      <div class="scroll-x">
        <table class="clients">
          <thead>
            <tr>
              <th>Client</th><th>Leads</th><th>Tags</th><th>Seen</th><th>
                State
              </th>
            </tr>
          </thead>
          <tbody>
            {#each data.clients as c (c.id)}
              {@const lacking = c.projects.filter((p) => p.missing.length > 0)}
              <tr data-client={c.id}>
                <td title={[c.id, c.owner, c.version, ...c.facts].join(" · ")}>
                  {c.display}
                </td>
                <td>
                  {#each c.projects as p, i (p.project)}{i > 0 ? ", " : ""}<a
                      href={p.href}
                    >
                      {p.project}
                    </a>{/each}
                </td>
                <td>{c.tags.join(", ")}</td>
                <td><Age at={c.last_seen} age={c.last_seen_age} /></td>
                <td title={stateTitle}>
                  {c.alive
                    ? "alive"
                    : "stale"}{#each lacking as p (p.project)}{` · missing ${p.missing.join(", ")}${
                      c.projects.length > 1 ? ` for ${p.project}` : ""
                    }`}{/each}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
</Layout>
