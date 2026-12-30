---
status: shipped
opened: 2026-12-30
updated: 2026-12-30
task: AB-4316
branch: task/ab-4316
prs: []
---

# Audit: client.toml keys, switches and environment variables through the loader

## Goal

The tracker doc `research/ab-4070-mingbird-local-harness` (arXiv 2610.02001,
Section 4; "What to try", item 2) carries over a method from that paper. Its
authors walked 49 configuration surfaces and found a config section dropped
by a whitelist while 625 tests passed, because the tests injected the config
dict and skipped the loader (their A1). They also found an ablation switch
that turned off only one branch of what it named (A2). This task applies the
method to autobahn-client:

- list every client.toml key, project switch and environment variable that
  changes dispatch, supervisor or worker behaviour;
- for each, name a test that reaches it by parsing real text or a real
  environment, or say "none";
- add a loader-level test for each gap, or report a dropped setting;
- check that each on/off switch turns off all it is documented to.

This applies a method. It did not start from a known bug. The refuting
result would be that every surface already had a loader-level test. That is
not the outcome: 15 keys and two copy paths had none (below).

## Outcome

- No setting is dropped between client.toml and the code that acts on it.
  Every struct under `Config` derives `Deserialize` with
  `deny_unknown_fields` (`crates/autobahn-client/src/config.rs`). None uses
  `skip_deserializing` or a hand-written `Deserialize` (search below). So an
  unknown key is refused, and a known key is read.
- Two places copy the config after the parse, and those are where an A1 can
  happen here:
  1. The sandboxed worker's client reads a copy of client.toml
     (`Config::worker_view`, written as TOML at `dispatch.rs:1789`). `toml`
     leaves out each `skip_serializing` field of `WorkerConfig`
     (`subscription`, `api_credit`, `idle_timeout_minutes`,
     `result_grace_seconds`, `gateway`, `needs_lease`,
     `autobahn_mcp_servers`). The doc comment said "every field but
     `token`, `set_env` and `set_env_from_file`". The test
     `worker_view_names_the_dispatched_server_and_drops_secrets` compared
     the views with `serde_json::to_value`, which skips the same fields, so
     it could not see the loss. Nothing a worker's client does reads those
     fields: it serves `list_workers` (agent, model, billing, notes and
     `WorkerConfig::check`, which reads none of them; `dispatch.rs:952`),
     `job_status`, `wait_job` and `extend_job` (job files, not the config),
     and `review_tier` (`[review]`, left out by design). So the drop
     changes no behaviour today. The new test
     `config_worker_view_file_reads_back_what_list_workers_shows` writes
     the file as dispatch does, reads it back with `Config::parse`, checks
     that `list_workers` shows the same thing, and pins the dropped fields.
     The doc comment of `WorkerConfig::worker_view` now names them.
  2. The supervisor reads `spec.json` (`jobfiles::Spec`), which dispatch
     builds from the config (`dispatch.rs:1815-1863`). The skipped worker
     fields reach the supervisor as their own spec fields
     (`idle_timeout_ms`, `result_grace_ms`, `gateway`,
     `autobahn_mcp_servers`, `api_credit`). Every test in
     `tests/dispatch.rs` and `tests/supervisor.rs` builds the `Config` and
     `WorkerConfig` structs (`fn worker`, `fn dispatcher_cfg`) or sets the
     spec through hooks (`h.idle_timeout_ms`), so client.toml text to spec
     had no test. The new test
     `client_toml_keys_the_supervisor_reads_reach_spec_json` writes
     client.toml, loads it with `Config::load`, dispatches, and checks each
     key in spec.json.
- Keys with no test that parsed them, before this change: `allow_api_billing`,
  `[leads] credentials_warn_hours`, `[isolation] deny_read`, `[gateway]
  lease_wait_s` and `lease_ttl_s`, `[subscriptions.*.api_credit]
  workspace_id` and `allow_over_credit` (default only), `[push] urls`,
  `ssh_commands` and `receive_packs`, `[gc] build_dirs`, `[maintain]
  interval_minutes`, and the worker keys `max_jobs`, `model_name` and
  `attribution`. Each is now parsed by `Config::parse` and read back through
  the accessor or check dispatch uses
  (`config_keys_without_another_loader_test_reach_their_readers`, and
  `max_jobs` in the worker-view test).
- `needs_lease`, `lease_wait_s` and `lease_ttl_s` are read by nothing outside
  `config.rs`. That is as documented: "parsed and have no effect yet"
  (`README.md:340`, `config.rs:1460`). They are inert, not dropped.
- Switches: none turns off less than it says it does. One switch had a path
  with no test: `[memory] enabled = false` in an attempt group.
  `groups.rs:761` reads the switch itself, apart from `dispatch.rs:1376`, and
  only `pickup` and single dispatch had an "off" test. The new test
  `memory_off_in_client_toml_makes_an_attempt_group_fetch_nothing` covers
  it. Of the seven tools `docs/design.md` (section on the worker's client)
  says `AUTOBAHN_WORKER` refuses, `complete` and `cancel_job` had no test
  through the binary. They are added to
  `a_dispatched_worker_cannot_pickup_checkpoint_or_dispatch`.
- Environment variables: all are read through clap `env`, `std::env::var*`,
  or the environment the client captures at start (`main.rs:181`, passed to
  `Dispatcher` as `parent_env`). Not reached by any test: `GIT_SSH_COMMAND`
  and `GIT_SSH` (`git.rs:219`, `git.rs:246`), `AUTOBAHN_AGENT` and
  `AUTOBAHN_MACHINE` (clap `env` on `main.rs`; tests pass the flags), and
  `CLAUDE_CODE_OAUTH_TOKEN` in `LeadEnv::from_process` (tests build
  `LeadEnv`). No test was added for these; see "Left to do".

## Method (to repeat it)

1. Keys. Every `pub` field of every `pub struct` in `config.rs`, made into a
   list `Struct.field` (131 lines; `JobIsolation` is not deserialized and is
   skipped):

   ```sh
   awk '/^pub struct [A-Za-z]+ \{/{s=$3; next} s && /^\}/{s=""} s && /^    pub [a-z_0-9]+:/{f=$2; sub(":","",f); print s"."f}' crates/autobahn-client/src/config.rs > /tmp/keys.txt
   ```

   Then check that nothing bypasses the derive:

   ```sh
   grep -rn 'skip_deserializing\|impl<.de> Deserialize\|deserialize_with' crates/autobahn-client/src
   ```

   (Hits are only in `leads/server.rs`, `jobfiles.rs` and `mcp.rs`, none in a
   config struct.)
2. Tests that parse a key. This script collects the test text of the crate
   (`#[cfg(test)]` onwards in each `src` file, `tests.rs` files, and
   `tests/**`). It prints each key with the tests where it is assigned in
   TOML text (`key =`, `\nkey =`, or a `[table.key]` header) and the
   enclosing function. Run it as
   `python3 -I scan.py crates/autobahn-client /tmp/keys.txt`. The run behind
   this entry was on 83191f7, before the tests below were added.

   ```python
   import re, sys, pathlib
   root = pathlib.Path(sys.argv[1])
   keys = [l.strip() for l in open(sys.argv[2]) if l.strip()]
   texts = {}
   for p in sorted((root/'src').rglob('*.rs')):
       t = p.read_text()
       if p.name == 'tests.rs':
           texts[str(p.relative_to(root))] = t
       else:
           i = t.find('#[cfg(test)]')
           if i >= 0: texts[str(p.relative_to(root))] = t[i:]
   for p in sorted((root/'tests').rglob('*.rs')):
       texts[str(p.relative_to(root))] = p.read_text()
   fnpat = re.compile(r'\bfn ([a-z_0-9]+)\s*[(<]')
   for k in keys:
       s, f = k.split('.')
       if s == 'JobIsolation': continue
       pat = re.compile(r'(?:(?<![\w.])|(?<=\\n)|(?<=\\t))(?<!let )(?<!let mut )' + re.escape(f) + r'\s*=\s*[^=]|\[(?:[a-z_]+\.)?' + re.escape(f) + r'[\].]')
       hits = []
       for name, t in texts.items():
           for m in pat.finditer(t):
               fns = fnpat.findall(t[:m.start()])
               hits.append(f"{name}::{fns[-1] if fns else '?'}")
       uniq = list(dict.fromkeys(hits))
       print(f"{k}\t{len(uniq)}\t" + ", ".join(uniq[:6]))
   ```

   A field name shared by several structs (`enabled`, `workers`, `projects`,
   `repo`, `command`, `burn_window_hours`, `interval_minutes`, `worker`)
   matches in every one of them. Those, and every key with fewer than three
   hits, were checked by hand: is the text under the right table, and does
   the test assert on the value or its effect? That check moved
   `allow_over_credit`, `max_jobs` and `[maintain] interval_minutes` to the
   gap list. Their hits were struct assignments, a doc comment, or
   `[resume] interval_minutes`.
3. Copy paths. Every place the config is written out or copied after the
   parse:

   ```sh
   grep -rn 'worker_view\|toml::to_string\|Config::load\|Config::parse\|worker_config' crates/autobahn-client/src --include=*.rs
   ```

   Also every `skip_serializing` field of `WorkerConfig`, matched to the
   `Spec` field that carries it (`jobfiles.rs:513`).
4. Environment variables:

   ```sh
   grep -rn 'env::var\(_os\)\?(\|var_os(\|env::vars' crates/autobahn-client/src
   grep -rn 'env = "' crates/autobahn-client/src
   grep -rhn 'const [A-Z_]*ENV[A-Z_]*: &str = "[A-Z_]*"' crates/autobahn-client/src
   grep -rn 'k == "\|k == [A-Z_]*ENV\|\.find(|(k, _)|' crates/autobahn-client/src
   ```

   For each name, a test reaches it if it starts the binary with `.env(...)`,
   passes the name in the environment a `Dispatcher` is built with (the
   path `main.rs` uses), or sets it with `set_var` before the reading code
   runs.
5. Switches: every `bool` key and every value documented as "0 (or `""`, or
   `[]`) turns it off". Search the non-test code for each read site, compare
   it with what `README.md` and `docs/design.md` say the switch turns off,
   and look for a test of the off side.

The scope is autobahn-client. The server's settings (for example the
project's `lead.enabled`, enforced in three places per `docs/design.md`,
"Lead settings") are outside it, apart from where the client reads them.

## Keys

"parse" is a unit test that deserializes TOML text into `Config` or into
the sub-table's struct (`toml::from_str`, or `Config::parse` when the test
also needs its checks). "file" is a test that writes client.toml and has the
binary or `Config::load` read it. "new" is a test added in this change. A
sub-table parse is enough: the parent only nests it with `#[serde(default)]`.

| Key | Test through the loader before this change | Added |
| --- | --- | --- |
| `server` | parse: `config::tests::parses_example`; file: `tests/sandbox/linux.rs::a_workers_client_starts_when_client_toml_is_denied`, `mcp::tests::the_tools_use_the_current_server` | |
| `allow_api_billing` | none (struct: `tests/dispatch.rs:460`) | new: `config_keys_without_another_loader_test_reach_their_readers` |
| `dispatch_policy` | parse: `config::tests::dispatch_policy_parses_and_is_optional` | |
| `autobahn_mcp_servers` (top and worker) | parse: `config::tests::autobahn_mcp_servers_per_worker_top_level_and_default` | new: spec test (worker's list reaches spec.json) |
| `[roles.*] token_env`, `extra_mcp_servers` | parse: `roles::tests` helper `t`; file: `tests/service_install.rs::install_writes_every_roles_token` (`token_env`) | |
| `[gc] worktree_retention_days`, `job_dir_retention_days` | file: `tests/supervisor.rs::gc_dry_run_changes_nothing_and_lists_what_gc_removes` | |
| `[gc] uploaded_retention_days` | file: `tests/supervisor.rs::gc_dry_run_lists_uploaded_job_dirs_with_their_size` | |
| `[gc] build_dirs` | none (spec set directly: `tests/supervisor.rs:5701`) | new: unit test and spec test |
| `[maintain] worker` | parse: `maintain::tests::maintain_refuses_an_unrestricted_worker_before_sweeping` | |
| `[maintain] interval_minutes` | none | new: unit test |
| `[resume] interval_minutes` | parse: `config::tests::resume_takes_its_worker_per_project`; file: `tests/supervisor.rs::service_once_leaves_resume_off_when_its_interval_is_0` | |
| `[resume.projects.*] worker`, `repo`, `systemslab_url` | parse: `config::tests::resume_takes_its_worker_per_project` | |
| `[resume.projects.*] systemslab` | file: `tests/supervisor.rs` helper `resume_config` | |
| `[gateway] url`, `token_file` | parse: `config::tests::parses_gateway` | new: spec test |
| `[gateway] lease_wait_s`, `lease_ttl_s` | none (default only, `parses_gateway`); inert by design | new: unit test |
| `[push] urls`, `ssh_commands`, `receive_packs` | none (struct: `tests/dispatch.rs::dispatcher_push`) | new: unit test and spec test |
| `[sweep] keep`, `engines` | parse: `config::tests::parses_sweep` | new: spec test |
| `[review] tiers`, `t1_model` | parse: `config::tests::review_tiers_are_off_by_default` | |
| `[memory] enabled` | parse: `config::tests::memory_delivery_is_off_by_default`; file: `tests/memory_cli.rs::memory_cli_binary_token_handling_and_end_to_end` | new: group test reads it from text |
| `[memory] human_token_cmd` | file: `tests/memory_cli.rs::memory_cli_binary_token_handling_and_end_to_end` | |
| `[isolation] enabled`, `[isolation.workers.*]`, `[isolation.projects.*]` (`enabled`, `read`, `ports`) | parse: `config::tests::isolation_for_job` | |
| `[isolation] tcp_ports` | parse: `config::tests::isolation_tcp_ports_parse_and_default_to_http_and_https` | |
| `[isolation] deny_read` | none | new: unit test |
| `[leads] enabled`, `projects` | parse: `config::tests::leads_tables_parse_with_defaults_and_case_insensitive_keys`; file: `leads::tests` test ending "[leads] turned off winds every lead down" (`src/leads/tests.rs:2815`) | |
| `[leads] max_concurrent` | parse: `leads::tests::max_concurrent_counts_every_project`, `a_lowered_max_concurrent_winds_the_newest_down` | |
| `[leads] tmux` | parse: `leads::tests::leads_check_prints_the_route` | new: spec test (`leads_tmux`) |
| `[leads] labels` | parse: `leads::registry::tests::tags_name_headless_workers_isolation_and_labels` | |
| `[leads] allow_unsandboxed_workers` | parse: `leads::registry::tests::unsandboxed_workers_refuse_leads_unless_allowed`, `leads::tests::unsandboxed_workers_refuse_launches_unless_opted_in` | |
| `[leads] subscription`, `subscriptions` | parse: `config::tests::lead_subscriptions_route_by_profile_and_are_checked` | |
| `[leads] credentials_warn_hours` | none (struct: `src/leads/tests.rs:3628`) | new: unit test |
| `[leads] stale_demand_minutes` | parse: `leads::decide::tests::a_huge_stale_demand_window_never_expires`, `leads::tests::the_loop_expires_the_suppression_after_the_configured_window` | |
| `[leads.projects.*] repo`, `command`, `enabled`, `start_after_minutes`, `min_gap_minutes`, `max_sessions_per_day`, `suspend_grace_minutes`, `idle_minutes` | parse: `config::tests::leads_tables_parse_with_defaults_and_case_insensitive_keys`; file: `tests/leads.rs::a_default_profile_lead_has_no_claude_config_dir_in_a_real_tmux` (`start_after_minutes`, `min_gap_minutes`) | |
| `[leads.projects.*] research_inbox`, `ready_aged`, `ready_aged_minutes` | parse: `leads::tests::demand_asks_carry_each_projects_opt_ins`; `config::tests::ready_aged_minutes_out_of_range_is_refused_on_load` | |
| `[host] min_available_mib`, `max_agent_jobs` | parse: `config::tests::host_values_that_cannot_gate_are_refused`, `host::tests::the_gate_names_the_limit_it_holds_on` | |
| `[host] admission_settle_secs` | parse: `host::tests::an_admission_holds_the_floor_for_the_settle_time` | |
| `[host] lead_memory_high_mib`, `lead_memory_max_mib` | parse: `leads::tests::the_host_floor_defers_a_launch_until_memory_frees` | |
| `[host] job_memory_high_mib` | parse: `config::tests::host_values_that_cannot_gate_are_refused` (`job_properties`) | |
| `[host] job_memory_max_mib` | file: `tests/interrupt.rs::a_client_whose_binary_was_deleted_still_starts_scoped_jobs` | |
| `[subscriptions.*] vendor`, `profile`, `profile_env` | parse: `config::tests::lead_subscriptions_route_by_profile_and_are_checked` | |
| `[subscriptions.*] automatic_share`, `pacing`, `burn_window_hours`, `burn_share` | parse: `config::tests::subscription_pacing_keys_parse_with_defaults`; `budget::tests` helper `sub` | |
| `[subscriptions.*] credentials`, `keychain_service` | parse: `budget::tests::a_missing_credentials_file_reads_the_profiles_keychain_item` | |
| `[subscriptions.*] usage_url` | parse: `budget::tests::the_budget_reads_usage_with_the_keychains_token` | |
| `[subscriptions.*.api_credit] grant_usd`, `cycle_day`, `reserve_usd` | parse: `config::tests::api_credit_tables_parse_and_are_checked`; `credit::tests` helper `credit` | |
| `[subscriptions.*.api_credit] admin_key_env`, `api_key_id`, `cost_url` | parse: `credit::tests::the_spend_is_read_with_the_admin_key_and_the_filter` | |
| `[subscriptions.*.api_credit] burn_window_hours`, `poll_minutes`, `stale_minutes` | parse: `credit::tests::readings_are_cached_for_poll_minutes`, `a_failed_read_fails_closed_after_the_stale_bound`, the `burn_window_hours = 0` case in `credit::tests` | |
| `[subscriptions.*.api_credit] workspace_id` | none | new: unit test (parse and check; the query parameter at `credit.rs:352` is still untested) |
| `[subscriptions.*.api_credit] allow_over_credit` | none (default only; struct: `tests/dispatch.rs:8663`) | new: unit test |
| worker `agent`, `model`, `billing`, `headless`, `command`, `token_env` | parse: `config::tests::parses_example` | |
| worker `subscription` | parse: `config::tests::subscriptions_resolve_and_bad_references_are_refused` | |
| worker `api_credit` | parse: `config::tests::api_credit_tables_parse_and_are_checked` | |
| worker `token` | file: `tests/dispatch.rs:7298` (worker's own client) | |
| worker `env` | file: `tests/require_env.rs` helper `write_config` | |
| worker `set_env`, `set_env_from_file` | file: `config::tests::set_env_needs_a_private_file_and_is_not_serialized` | |
| worker `max_minutes`, `idle_timeout_minutes` | parse: `config::tests::max_minutes_takes_the_old_name_and_writes_it` | new: spec test |
| worker `result_grace_seconds` | parse: `config::tests::result_grace_defaults_clamps_and_applies_to_claude_stream_json_only` | new: spec test |
| worker `max_jobs` | none (struct: `tests/supervisor.rs:2614`) | new: worker-view test |
| worker `gateway`, `needs_lease` | parse: `config::tests::parses_gateway` | new: spec test (`gateway`) |
| worker `notes` | file: `tests/worker_guard.rs::without_the_variable_select_attempt_is_not_refused` | |
| worker `trajectory_format`, `trajectory_stdout` | parse: `config::tests::antigravity_stream_requires_trajectory_stdout`; file: `tests/require_env.rs` | |
| worker `model_name`, `attribution` | none (struct: `tests/dispatch.rs::with_attribution`, `config.rs:2694`) | new: unit test |

Project opt-in outside client.toml: `.autobahn/review-tiers.toml`
(`review_tier.rs:40`). Its rules are parsed from text in
`review_tier::tests`.

## Environment variables

Test-only hooks are left out: `AUTOBAHN_TEST_*`,
`AUTOBAHN_SANDBOX_RUN_MUTANT` and `SWEEP_TEST_ORPHAN_KIND`. Each is read only
under `cfg!(debug_assertions)` or inside a test. So are names dispatch sets
for the worker and never reads (`AUTOBAHN_SANDBOX`, `AUTOBAHN_TASK`,
`CARGO_TARGET_DIR`).

| Variable | Read at | Test through the real environment |
| --- | --- | --- |
| `AUTOBAHN_URL` | clap `env` (`main.rs:49` and each subcommand) | `tests/journal_sync.rs` |
| `AUTOBAHN_TOKEN` | clap `env` | `tests/memory_cli.rs`, `tests/service_install.rs` |
| `AUTOBAHN_STATE_DIR` | clap `env` | `tests/service_install.rs`, `tests/sandbox/linux.rs` |
| `AUTOBAHN_AGENT`, `AUTOBAHN_MACHINE` | clap `env` (`main.rs:45`, `main.rs:65`) | none (tests pass `--agent`/`--machine`, `tests/handoff.rs:737`) |
| `AUTOBAHN_SESSION` | clap `env` (`notices.rs:71`) | `tests/notices.rs` |
| `AUTOBAHN_CONFIG` | `Config::default_path` (`config.rs:1610`) | `tests/leads.rs`, `tests/memory_cli.rs` |
| `XDG_CONFIG_HOME`, `HOME` | `Config::default_path`, `memory_cli.rs:165` | `tests/memory_cli.rs` |
| `AUTOBAHN_WORKER` | `main.rs:142`, `notices.rs:747`, `service.rs:428`, `gc.rs:1810` | `tests/worker_guard.rs` (and `complete`, `cancel_job` now) |
| `AUTOBAHN_LEAD_UNATTENDED`, `AUTOBAHN_LEAD_SUBSCRIPTION` | `dispatch/scope.rs:51` (captured environment) | `tests/dispatch.rs` (`dispatcher_env`), `tests/supervisor/groups.rs` |
| `AUTOBAHN_SUPERVISOR` | `supervisor.rs:44`, `procs.rs:1369` | `tests/supervisor.rs` |
| `CLAUDE_CONFIG_DIR` | `budget.rs:442`, `notices.rs:760`, `mcp.rs:862`, `leads/preflight.rs:129` | `tests/lead_usage.rs`, `tests/leads.rs`, `tests/notices.rs` |
| `CLAUDE_CODE_OAUTH_TOKEN` | `leads/preflight.rs:133` | none (tests build `LeadEnv`) |
| `CLAUDE_CODE_SESSION_ID`, `PI_CODING_AGENT` | `mcp.rs:779` | `tests/lead_usage.rs` |
| `CLAUDE_CODE_MESSAGING_SOCKET` | `notices.rs:793` | `tests/notices.rs` |
| `PI_CODING_AGENT_DIR`, `PI_CODING_AGENT_SESSION_DIR` | `lead_usage.rs:274` | `tests/lead_usage.rs` (`PI_CODING_AGENT_SESSION_DIR`); `PI_CODING_AGENT_DIR` through `from_env_with` in unit tests only |
| `GIT_SSH_COMMAND`, `GIT_SSH` | `git.rs:219`, `git.rs:246` | none (`core.sshCommand` is tested, `tests/push_transport.rs`) |
| a worker's `token_env` name | `WorkerConfig::resolve_token` (captured environment) | `tests/dispatch.rs` (`WORKER_TOKEN`) |
| a role's `token_env` name | `roles.rs:250` | `tests/supervisor/roles.rs` |
| a worker's `env` names | `Dispatcher::worker_env` | `tests/require_env.rs` |
| the `admin_key_env` name | `credit.rs:335` | `credit::tests::the_spend_is_read_with_the_admin_key_and_the_filter` (`set_var`) |
| `PATH` | `service.rs:255` (service install) | `tests/service_install.rs` |

## Switches

| Switch | Read sites outside tests | Off turns off all it says? |
| --- | --- | --- |
| `allow_api_billing` | `WorkerConfig::check` only, through `Config::check_dispatch` (dispatch, `groups.rs`, `experiment.rs`, `require_env`), `list_workers` (`dispatch.rs:958`) and `leads/registry.rs:60` | yes |
| worker `headless` | `WorkerConfig::check` (`config.rs:2131`); `leads/cli.rs:470` lists | yes |
| `[leads] enabled` | `LeadsConfig::enabled_projects`, `leads/mod.rs:931,1021,1860,2671` | yes; off winds leads down, tested from a file (`src/leads/tests.rs:2815`) |
| `[leads.projects.*] enabled` | `LeadProject::enabled` through `enabled_projects`, `leads/mod.rs:1862`, `leads/cli.rs:187` | yes |
| `allow_unsandboxed_workers` | `leads/registry.rs:86,94,219,223`, `leads/cli.rs:646` | yes |
| `research_inbox`, `ready_aged` | `leads/mod.rs:868-869` into the demand ask | yes |
| `[isolation] enabled` and per-worker/project `enabled` | one function, `IsolationConfig::for_job`, read at `dispatch.rs:1739` and `leads/registry.rs:77,110` | yes |
| `[review] tiers` | `review_tier.rs:751,760` | yes |
| `[memory] enabled` | `dispatch.rs:1376` (with the `JobOptions` override), `groups.rs:761`, `mcp.rs:797` into `lib.rs:862` | yes; the group path had no "off" test (new) |
| `allow_over_credit` | `dispatch.rs:1290-1325`; group slots, resume and maintain go through `dispatch_opts` | yes |
| worker `gateway` | `dispatch.rs:1347`, `groups.rs:960` | yes |
| `needs_lease`, `lease_wait_s`, `lease_ttl_s` | none | inert, as documented |
| `AUTOBAHN_WORKER` | `mcp.rs:377` refuses the seven tools `docs/design.md` names, plus `record_lead_usage`; `main.rs:235` starts no recovery, upload or sweep | yes; `complete` and `cancel_job` now tested |
| `[resume] interval_minutes = 0` | `ResumeConfig::interval` | yes, `service_once_leaves_resume_off_when_its_interval_is_0` |
| `idle_timeout_minutes = 0`, `result_grace_seconds = 0` | `WorkerConfig::idle_timeout`, `result_grace`, into spec.json | yes (accessor tests) |
| `burn_window_hours = 0` | `budget.rs`, `credit.rs:256` | yes, `budget::tests::burn_window_hours_zero_disables_the_burn_window` |
| `attribution = ""` | `WorkerConfig::attribution_line` | yes (new unit test) |
| `[gc] build_dirs = []` | `GcConfig::build_dirs` into spec.json | yes (new unit test) |

## Decisions

- The worker-view drop is recorded and pinned, not fixed. Writing those
  fields into the worker's copy would show a sandboxed worker more than it
  needs. No worker-side tool reads them. The test fails first if one comes
  to.
- `[host]` is left out of the spec test. Its memory keys make dispatch start
  the job in a systemd scope, which the test machine may not have.
  `tests/interrupt.rs` already reads `job_memory_max_mib` through the
  binary.
- The spec test cancels the job once spec.json is read. It checks what
  dispatch wrote, not what the supervisor then does: each spec field's
  effect has its own test with the spec set directly.

## Ruled out

- A test that serializes every `Config` field and compares the round trip.
  It would flag each `skip_serializing` field, all of which are deliberate
  (spec.json and the worker copy carry them some other way or not at all),
  and it would not show that a consumer reads a key. Reopen if a field is
  ever added to `Config` without a parse test, which the scan above would
  find.

## Left to do

- `GIT_SSH_COMMAND` and `GIT_SSH` (`git.rs:219,246`) decide whether git runs
  with `BatchMode=yes`, and no test sets them. A test needs a child process
  with the variable set and an ssh remote (a fake `ssh` on `PATH` would do).
- `AUTOBAHN_AGENT` and `AUTOBAHN_MACHINE` are read only through clap's `env`
  attribute; no test sets them. `CLAUDE_CODE_OAUTH_TOKEN` is read in
  `LeadEnv::from_process`, which no test calls.
- The `workspace_ids[]` query parameter (`credit.rs:352`) has no test; the
  key is now parsed, but the request it shapes is not checked.

## Verification

See "How to verify" in the branch's handoff; the commands are
`cargo test --locked -p autobahn-client config`, the three integration
tests named above, and `.autobahn/pre-handoff`.
