<script lang="ts">
  // `/accounts` (AB-5349): where does each subscription's automatic-work
  // budget stand? One table per client, one row per subscription: the
  // state badge first, then the usage bar (used against allowed against
  // 100%), the thresholds and the reset. Stale data is marked, not hidden.
  import Age from "../lib/Age.svelte";
  import Layout from "../lib/Layout.svelte";
  import type {
    AccountRow,
    AccountsClient,
    AccountsData,
  } from "../lib/types/api";

  let { data }: { data: AccountsData } = $props();

  const BADGE: Record<string, string> = {
    running: "moving",
    paused: "needs-you",
    unlimited: "with-lead",
    unknown: "waiting",
  };

  function pct(x: number | null): string {
    return x === null ? "–" : `${Math.round(x * 10) / 10}%`;
  }

  function width(x: number): string {
    return `${Math.min(Math.max(x, 0), 100)}%`;
  }

  // Red only when the budget pauses: rounded numbers can read equal while
  // the subscription still runs.
  function over(r: AccountRow): boolean {
    return r.badge === "paused";
  }

  function leftOut(c: AccountsClient): string {
    const parts: string[] = [];
    const n = (k: number, one: string) => `${k} ${one}${k === 1 ? "" : "s"}`;
    if (c.left_out_subscriptions > 0) {
      parts.push(n(c.left_out_subscriptions, "subscription"));
    }
    if (c.left_out_routes > 0) parts.push(n(c.left_out_routes, "route"));
    return parts.length > 0 ? `left out: ${parts.join(", ")}` : "";
  }

  function routes(r: AccountRow): string {
    const parts: string[] = [];
    if (r.workers.length > 0) parts.push(`workers ${r.workers.join(", ")}`);
    if (r.leads) {
      parts.push(
        r.lead_projects.length > 0
          ? `leads ${r.lead_projects.join(", ")}`
          : "leads",
      );
    }
    return parts.join(" · ");
  }

  function burn(r: AccountRow): string {
    return r.burn_window_hours > 0
      ? `${r.burn_window_hours} h → ${r.burn_share_percent}%`
      : "off";
  }
</script>

<Layout>
  <h1>Accounts</h1>

  {#if data.sign_in_needed}
    <p class="muted">Sign in to see your accounts.</p>
  {:else}
    {#each data.clients as c (c.id)}
      <section class="account-client" data-client={c.id}>
        <h2>
          {c.display}
          {#if !c.alive}<span class="badge quiet">stale</span>{/if}
          {#if c.budget_unreadable}<span class="badge waiting">
              budget unreadable
            </span>{/if}
        </h2>
        <p class="muted">
          {c.owner} · seen <Age at={c.last_seen} age={c.last_seen_age} />
          {#if leftOut(c)}· <span class="left-out">{leftOut(c)}</span>{/if}
        </p>
        <div class="scroll-x">
          <table class="accounts">
            <thead>
              <tr>
                <th>State</th><th>Subscription</th><th>Used / allowed</th><th>
                  Share
                </th><th>Pacing</th><th>Burn</th><th>Resets</th><th>
                  Read
                </th><th>Routes</th>
              </tr>
            </thead>
            <tbody>
              {#each c.subscriptions as r (r.name)}
                <tr
                  class:stale={r.stale}
                  data-subscription={r.name}
                  data-state={r.state}
                >
                  <td>
                    <span class="badge {BADGE[r.badge] ?? 'waiting'}">
                      {r.badge}
                    </span>
                    <span class="muted">{r.reason}</span>
                    {#if r.stale}<span class="badge quiet">stale</span>
                      <span class="stale-reason">{r.stale_reason}</span>{/if}
                  </td>
                  <td title={r.vendor}>{r.name}</td>
                  <td class="usage">
                    {#if r.used_percent !== null || r.allowed_percent !== null}
                      <span
                        class="usage-bar"
                        class:over={over(r)}
                        title="used {pct(r.used_percent)} · allowed {pct(
                          r.allowed_percent,
                        )} · of 100%"
                      >
                        {#if r.used_percent !== null}<span
                            class="used"
                            style:width={width(r.used_percent)}
                          ></span>{/if}
                        {#if r.allowed_percent !== null}<span
                            class="allowed"
                            style:left={width(r.allowed_percent)}
                          ></span>{/if}
                      </span>
                    {/if}
                    {pct(r.used_percent)} / {pct(r.allowed_percent)}
                  </td>
                  <td class="short">{r.share_percent}%</td>
                  <td class="short">
                    {r.pacing}{r.phase !== null ? ` · ${r.phase}` : ""}
                  </td>
                  <td class="short">{burn(r)}</td>
                  <td class="short">
                    {#if r.resets_at !== null && r.resets_in !== null}
                      <Age at={r.resets_at} age={r.resets_in} />
                    {/if}
                  </td>
                  <td class="short">
                    {#if r.read_at !== null && r.read_age !== null}
                      <Age at={r.read_at} age={r.read_age} />
                    {/if}
                  </td>
                  <td>{routes(r)}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      </section>
    {:else}
      <p class="muted">None.</p>
    {/each}
  {/if}
</Layout>
